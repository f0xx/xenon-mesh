#![warn(
    clippy::string_slice,
    clippy::indexing_slicing,
    clippy::await_holding_lock
)]
#![cfg_attr(test, allow(clippy::indexing_slicing))]

mod actor;
mod adapt;
mod browse;
mod calendar;
mod chat_search;
mod cli;
mod code_rag;
mod config;
mod cron;
mod discover;
mod events;
mod exec_sandbox;
mod executor;
mod flights;
mod git_cmd;
mod git_sync;
mod hermes;
mod hub;
mod identity;
mod idle;
mod ir;
mod journal;
mod knowledge;
mod mcp;
mod mentions;
mod mesh_tls;
mod migrate;
mod models;
mod openai_api;
mod orchestrate;
mod patch_audit;
mod pulse;
mod quarantine;
mod repo_rules;
mod retrieve;
mod roles;
mod sandbox;
mod storage;
mod suggest;
mod templates;
mod text;
mod tools;
mod usage;
mod utf8;
mod watcher;
mod web_ui;

use anyhow::{bail, Context, Result};
use config::{redact_url, AppConfig, NodeMode};
use models::ModelHub;
use std::sync::Arc;
use storage::pb::cluster_service_server::{ClusterService, ClusterServiceServer};
use storage::pb::{
    ChannelRecord, ContextQuery, ListChannelsRequest, ListChannelsResponse, NodeTaskRequest,
    NodeTaskResponse, SessionMessage, SyncAck, SyncEnvelope,
};
use storage::{ChannelRow, Storage};
use tonic::{transport::Server, Request, Response, Status};
use tracing::{error, info, warn};

struct NodeRpcServer {
    cfg: Arc<AppConfig>,
    db: Arc<Storage>,
    hmac_key: [u8; 32],
    peer_keys: std::collections::HashMap<String, [u8; 32]>,
}

#[tonic::async_trait]
impl ClusterService for NodeRpcServer {
    async fn sync_contexts(&self, req: Request<SyncEnvelope>) -> Result<Response<SyncAck>, Status> {
        let node_claim = req
            .metadata()
            .get("x-xmesh-node")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("unknown")
            .to_string();
        let ts = req
            .metadata()
            .get("x-xmesh-ts")
            .and_then(|v| v.to_str().ok())
            .and_then(|text| text.parse().ok())
            .unwrap_or(0);
        let sig = req
            .metadata()
            .get("x-xmesh-sig")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let env = req.into_inner();
        let body = hub::sync_body(&env);
        let verified_node = identity::resolve_peer(&self.peer_keys, &node_claim, ts, &sig, &body)
            .map_err(Status::permission_denied)?;
        let (mut ok, mut skip) = (0u32, 0u32);
        for ch in &env.channels {
            if ch.visibility != "public" {
                skip += 1;
                continue;
            }
            self.db
                .upsert_channel(&ChannelRow::from_proto(ch))
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
            ok += 1;
        }
        for mut e in env.entries {
            e.origin_node = verified_node.clone();
            match self.db.upsert_proto(&e, false).await {
                Ok(true) => ok += 1,
                Ok(false) => skip += 1,
                Err(err) => return Err(Status::internal(err.to_string())),
            }
        }
        for actor in &env.actors {
            let row = crate::actor::ActorRow {
                actor_id: actor.actor_id.clone(),
                pubkey: actor.pubkey.clone(),
                display_name: actor.display_name.clone(),
                added_by_sig: actor.added_by_sig.clone(),
                scopes: actor.scopes.clone(),
                revoked: actor.revoked,
            };
            self.db
                .upsert_actor(&row)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
            ok += 1;
        }
        for msg in &env.messages {
            if self
                .db
                .thread_visibility(&msg.channel_id, &msg.thread_id)
                .await
                .unwrap_or_default()
                == "private"
            {
                skip += 1;
                continue;
            }
            self.db
                .append_message(msg)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
            ok += 1;
        }
        Ok(Response::new(SyncAck {
            accepted_entries: ok,
            skipped_unchanged: skip,
        }))
    }

    async fn query_node_context(
        &self,
        req: Request<ContextQuery>,
    ) -> Result<Response<SyncEnvelope>, Status> {
        let ns = req.into_inner().namespace;
        self.db
            .export_public_envelope(&self.cfg.node.id, Some(&ns))
            .await
            .map(Response::new)
            .map_err(|e| Status::internal(e.to_string()))
    }

    async fn execute_task(
        &self,
        req: Request<NodeTaskRequest>,
    ) -> Result<Response<NodeTaskResponse>, Status> {
        executor::run_node_task(&self.cfg, &req.into_inner(), &self.hmac_key)
            .await
            .map(Response::new)
            .map_err(|e| Status::permission_denied(e.to_string()))
    }

    async fn list_channels(
        &self,
        _req: Request<ListChannelsRequest>,
    ) -> Result<Response<ListChannelsResponse>, Status> {
        let channels: Vec<ChannelRecord> = self
            .db
            .list_public_channels()
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .iter()
            .map(ChannelRow::to_proto)
            .collect();
        Ok(Response::new(ListChannelsResponse { channels }))
    }

    async fn append_message(
        &self,
        req: Request<SessionMessage>,
    ) -> Result<Response<SessionMessage>, Status> {
        let node_claim = req
            .metadata()
            .get("x-xmesh-node")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("unknown")
            .to_string();
        let ts = req
            .metadata()
            .get("x-xmesh-ts")
            .and_then(|v| v.to_str().ok())
            .and_then(|text| text.parse().ok())
            .unwrap_or(0);
        let sig = req
            .metadata()
            .get("x-xmesh-sig")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let msg = req.into_inner();
        let body = identity::canonical(
            "append",
            &[&msg.channel_id, &msg.thread_id, &msg.author, &msg.content],
        );
        let node_id = identity::resolve_peer(&self.peer_keys, &node_claim, ts, &sig, &body)
            .map_err(Status::permission_denied)?;
        if let Some(ch) = self
            .db
            .get_channel(&msg.channel_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
        {
            if ch.visibility == "private" {
                return Err(Status::permission_denied("channel is private"));
            }
            if ch.visibility == "shared" {
                let member = self
                    .db
                    .member_state(&ch.name, &node_id)
                    .await
                    .map_err(|e| Status::internal(e.to_string()))?;
                if member.is_none() {
                    return Err(Status::permission_denied("invitation required"));
                }
            }
        }
        let stored = self
            .db
            .append_public_message(&msg)
            .await
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let action = if models::is_human_role(&stored.author) {
            "chat.request"
        } else {
            "chat.reply"
        };
        let _ = self
            .db
            .record_audit(
                &node_id,
                action,
                &stored.channel_id,
                &stored.thread_id,
                &stored.content,
            )
            .await;
        Ok(Response::new(stored))
    }
}

fn usage() -> &'static str {
    "usage:\n  xmeshd\n  xmeshd cli [--url http://127.0.0.1:PORT]\n  xmeshd mcp\n  xmeshd actor invite|revoke
  xmeshd peer release <node_id>\n  xmeshd coordinator transit [--from <node>] <node>\n  xmeshd cron-tick --schedule-id <id> --slot <utc_minute>\n  xmeshd check [local.yaml] [cluster.yaml]\n  xmeshd models <base_url>\n  xmeshd migrate <from_url> <to_url>\n  xmeshd export <db_url> <out.pb.zst>\n  xmeshd import <db_url> <in.pb.zst>"
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("migrate") => {
            migrate::direct_migrate(
                args.get(2).context(usage())?,
                args.get(3).context(usage())?,
                false,
            )
            .await?;
            return Ok(());
        }
        Some("export") => {
            let db = Storage::connect(Some(args.get(2).context(usage())?), "/tmp/xmeshd-export.db")
                .await?;
            migrate::export_to_file(&db, "cli", None, args.get(3).context(usage())?).await?;
            return Ok(());
        }
        Some("import") => {
            let db = Storage::connect(Some(args.get(2).context(usage())?), "/tmp/xmeshd-import.db")
                .await?;
            db.init_messages_schema().await?;
            migrate::import_from_file(&db, args.get(3).context(usage())?, false).await?;
            return Ok(());
        }
        Some("models") => {
            let base = args.get(2).context(usage())?;
            let report = ModelHub::probe(base).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            return Ok(());
        }
        Some("cli") => {
            cli::run(&args[2..]).await?;
            return Ok(());
        }
        Some("cron-tick") => {
            cron_tick_cli(&args[2..]).await?;
            return Ok(());
        }
        Some("actor") => {
            actor_cli(&args[2..]).await?;
            return Ok(());
        }
        Some("check") => {
            let local = args
                .get(2)
                .map(String::as_str)
                .unwrap_or("/etc/xmeshd/local.yaml");
            let cluster = args
                .get(3)
                .map(String::as_str)
                .unwrap_or("/etc/xmeshd/cluster.yaml");
            let cfg = AppConfig::load(cluster, local)?;
            println!(
                "node={} mode={:?} http={} grpc={}",
                cfg.node.id, cfg.node.mode, cfg.node.http_addr, cfg.node.listen_addr
            );
            match &cfg.storage.primary_url {
                Some(url) if !url.is_empty() => println!("storage={}", redact_url(url)),
                _ => println!("storage={}", cfg.storage.fallback_sqlite),
            }
            if cfg.models.providers.is_empty() {
                println!(
                    "provider id=gemini kind=gemini chat={}",
                    cfg.gemini.chat_model
                );
            }
            for p in &cfg.models.providers {
                println!(
                    "provider id={} kind={} base={} chat={}",
                    p.id, p.kind, p.base_url, p.chat_model
                );
            }
            return Ok(());
        }
        Some("peer") => {
            peer_cli(&args[2..]).await?;
            return Ok(());
        }
        Some("coordinator") => {
            coordinator_cli(&args[2..]).await?;
            return Ok(());
        }
        Some("mcp") => {
            let local = args
                .get(2)
                .map(String::as_str)
                .unwrap_or("/etc/xmeshd/local.yaml");
            let cluster = args
                .get(3)
                .map(String::as_str)
                .unwrap_or("/etc/xmeshd/cluster.yaml");
            let cfg = AppConfig::load(cluster, local)?;
            let base = mcp::http_base(&cfg.node.http_addr);
            tracing::info!("mcp stdio bridge to {base}");
            return mcp::run_stdio_bridge(&base).await;
        }
        Some(other) => bail!("{}\nunknown command: {other}", usage()),
        None => {}
    }

    let cfg = Arc::new(AppConfig::load(
        "/etc/xmeshd/cluster.yaml",
        "/etc/xmeshd/local.yaml",
    )?);
    crate::templates::configure(&cfg.models.roles_dir, &cfg.models.patterns_dir);
    if let Err(err) = crate::templates::install_defaults() {
        warn!(
            "template install into {} and {} failed: {err}",
            crate::templates::roles_dir().display(),
            crate::templates::patterns_dir().display()
        );
    }
    let db = Arc::new(
        Storage::connect(
            cfg.storage.primary_url.as_deref(),
            &cfg.storage.fallback_sqlite,
        )
        .await?,
    );
    db.init_messages_schema().await?;
    ir::store_ready(&db).await?;
    journal::ensure_schema(&db).await?;
    if matches!(cfg.node.mode, NodeMode::Master) && db.get_channel("general").await?.is_none() {
        db.upsert_channel(&ChannelRow {
            name: "general".into(),
            visibility: "public".into(),
            namespace: "general".into(),
            origin_node: cfg.node.id.clone(),
            context_namespaces: vec!["general".into()],
            updated_at_ms: 0,
        })
        .await?;
    }

    let hmac_bytes = std::fs::read(&cfg.node.hmac_secret_path)
        .with_context(|| format!("reading HMAC secret {}", cfg.node.hmac_secret_path))?;
    let hmac_key = *blake3::hash(&hmac_bytes).as_bytes();
    let model_hub = ModelHub::from_config(&cfg)?;
    model_hub.set_node(&cfg.node.id).await;
    if let Some(provider) = hermes::detect(&cfg).await {
        model_hub.add_provider(provider).await;
    }
    if let Err(err) = model_hub.discover().await {
        warn!("model discovery failed: {err}");
    }
    info!("default model {}", model_hub.default_model().await);

    let status = Arc::new(tokio::sync::RwLock::new(web_ui::IndexStatus {
        phase: "ready".into(),
        mode: match cfg.node.mode {
            NodeMode::Master => "master".into(),
            NodeMode::Node => "node".into(),
        },
        embeddings: model_hub.embeddings_configured().await,
        ..Default::default()
    }));
    let node_key = cfg
        .node
        .node_key_path
        .as_deref()
        .and_then(|path| identity::key_from_file(std::path::Path::new(path)));
    let peer_keys = cfg
        .node
        .peer_keys_dir
        .as_deref()
        .map(|path| identity::load_peers(std::path::Path::new(path)))
        .unwrap_or_default();
    if cfg.node.node_key_path.is_some() && node_key.is_none() {
        warn!("node key path is set but the file could not be read");
    }
    info!(
        "node identity key present: {}, peer keys: {}",
        node_key.is_some(),
        peer_keys.len()
    );
    let idle_state = {
        let dir = idle::state_dir_for(&cfg.storage.fallback_sqlite);
        let hub = idle::HubIdle::new(dir);
        if matches!(cfg.node.mode, NodeMode::Master) {
            idle::boot_hub(&hub, &db, !db.used_fallback).await?;
        } else {
            hub.registry_loaded
                .store(true, std::sync::atomic::Ordering::SeqCst);
            hub.loads_open
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        std::sync::Arc::new(hub)
    };
    let web = Arc::new(web_ui::WebState {
        cfg: cfg.clone(),
        db: db.clone(),
        models: model_hub.clone(),
        hmac_key,
        node_key,
        peer_keys: peer_keys.clone(),
        status: status.clone(),
        presence: Arc::new(std::sync::Mutex::new(web_ui::Presence {
            channel: "general".into(),
            viewing: false,
        })),
        neighbors: Arc::new(std::sync::Mutex::new(Vec::new())),
        live: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        flights: std::sync::Arc::new(crate::flights::Board::new()),
        loads: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        local_inflight: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
        last_token_ms: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(storage::now_ms())),
        ir_spans: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        pulse: std::sync::Arc::new(crate::pulse::Board::new()),
        events: std::sync::Arc::new(crate::events::Bus::new()),
        coordinator_epoch: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(
            storage::now_ms() as u64,
        )),
        coordinator_id: std::sync::Arc::new(std::sync::Mutex::new({
            let stored = db
                .get_setting("active_coordinator")
                .await
                .unwrap_or_default();
            if !stored.trim().is_empty() {
                stored
            } else if matches!(cfg.node.mode, NodeMode::Master) {
                cfg.node.id.clone()
            } else {
                String::new()
            }
        })),
        actor_nonces: std::sync::Arc::new(crate::actor::ReplayWindow::new()),
        last_operator_activity_ms: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(
            storage::now_ms(),
        )),
        suspended: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        wake_gated: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        idle: idle_state,
        sandbox: {
            crate::exec_sandbox::gc_orphans(&cfg);
            let cap = crate::exec_sandbox::probe();
            if cap.sandbox {
                tracing::info!(python3 = cap.python3, sh = cap.sh, "sandbox probe passed");
            } else {
                tracing::warn!("sandbox probe failed; check, exec, and run_script stay off");
            }
            cap
        },
        patch_audit: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        usage: crate::usage::Ledger::start(db.clone()),
        usage_actors: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        cloud_models: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        search_gen: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        search_cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    if matches!(cfg.node.mode, NodeMode::Master) {
        if let Ok(rows) = db.list_cron_schedules(None).await {
            let _ = crate::cron::rewrite_managed(&rows);
        }
    }
    if matches!(cfg.node.mode, NodeMode::Master) {
        if let Ok(rows) = idle::load_registry(&db).await {
            if let Ok(mut guard) = web.loads.lock() {
                for row in rows {
                    guard.insert(row.node.clone(), row);
                }
            }
        }
    }
    let beat = web.clone();
    tokio::spawn(async move {
        loop {
            web_ui::heartbeat(&beat).await;
            tokio::time::sleep(std::time::Duration::from_secs(journal::HEARTBEAT_SECS)).await;
        }
    });
    let follow = web.clone();
    tokio::spawn(async move {
        web_ui::follow_hub_events(follow).await;
    });
    let neighbors = web.neighbors.clone();
    let publish = web.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        web_ui::publish_shared_outlines(publish).await;
    });
    let mtls = mesh_tls::load(&cfg.node);
    hub::set_client_tls(mtls.clone());
    let app = web_ui::ui_router(web.clone());
    let listener = tokio::net::TcpListener::bind(&cfg.node.http_addr).await?;
    let http_addr = listener.local_addr()?;
    if cfg.node.discover {
        discover::spawn(cfg.node.id.clone(), http_addr.port(), neighbors);
    }
    let http_app = app.clone();
    tokio::spawn(async move {
        if let Err(err) = axum::serve(
            listener,
            http_app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        {
            error!("HTTP server stopped: {err}");
        }
    });
    info!("HTTP UI listening on http://{http_addr}");
    if let (Some(addr), Some(cert), Some(key)) = (
        cfg.node.https_addr.clone().filter(|s| !s.trim().is_empty()),
        cfg.node
            .tls_cert_path
            .clone()
            .filter(|s| !s.trim().is_empty()),
        cfg.node
            .tls_key_path
            .clone()
            .filter(|s| !s.trim().is_empty()),
    ) {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        match axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key).await {
            Ok(tls) => match addr.parse::<std::net::SocketAddr>() {
                Ok(https) => {
                    info!("HTTPS UI listening on https://{https}");
                    let https_app =
                        app.into_make_service_with_connect_info::<std::net::SocketAddr>();
                    tokio::spawn(async move {
                        if let Err(err) =
                            axum_server::bind_rustls(https, tls).serve(https_app).await
                        {
                            error!("HTTPS server stopped: {err}");
                        }
                    });
                }
                Err(err) => warn!("HTTPS address {addr} is invalid: {err}"),
            },
            Err(err) => warn!("HTTPS disabled, certificate was not loaded: {err}"),
        }
    }

    if matches!(cfg.node.mode, NodeMode::Master) {
        if let Some(root) = cfg.git.bare_repos_root.clone() {
            let (db_bg, models_bg, st_bg) = (db.clone(), model_hub.clone(), status.clone());
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let r_clone = root.clone();
                let repos = tokio::task::spawn_blocking(move || {
                    git_sync::discover_bare_repos(std::path::Path::new(&r_clone))
                })
                .await
                .unwrap_or_default();
                let total = repos.len();
                {
                    let mut s = st_bg.write().await;
                    s.busy = true;
                    s.phase = "indexing".into();
                    s.total_repos = total;
                }
                for (ns, _) in &repos {
                    if storage::validate_channel_name(ns).is_err() {
                        warn!("skipping channel for {ns}: unsupported name");
                        continue;
                    }
                    if let Err(err) = db_bg.park_private_aside(ns).await {
                        warn!("channel {ns}: {err}");
                    }
                    if let Err(err) = db_bg.ensure_channel(ns, "public", "index").await {
                        warn!("channel {ns}: {err}");
                    }
                }
                for (idx, (ns, path)) in repos.into_iter().enumerate() {
                    {
                        let mut s = st_bg.write().await;
                        s.done_repos = idx;
                        s.current_repo = ns.clone();
                    }
                    info!("scanning repo [{}/{}]: {}", idx + 1, total, ns);
                    let ns_c = ns.clone();
                    let scan_fut =
                        tokio::task::spawn_blocking(move || git_sync::scan_bare_repo(&path, &ns_c));
                    let entries =
                        match tokio::time::timeout(std::time::Duration::from_secs(20), scan_fut)
                            .await
                        {
                            Ok(Ok(Ok(list))) => list,
                            Ok(Ok(Err(err))) => {
                                warn!("{err}");
                                continue;
                            }
                            _ => {
                                warn!("timed out scanning repo: {ns}");
                                continue;
                            }
                        };
                    let mut embed_ok = true;
                    for mut e in entries.into_iter().take(300) {
                        if db_bg
                            .is_unchanged(&e.id, &e.content_hash)
                            .await
                            .unwrap_or(false)
                        {
                            continue;
                        }
                        if embed_ok {
                            match models_bg.embed_text(&e.content).await {
                                Ok(emb) if !emb.is_empty() => {
                                    e.embedding = emb;
                                    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    warn!("embedding paused ({err}), saving raw text");
                                    embed_ok = false;
                                }
                            }
                        }
                        if db_bg.upsert_proto(&e, false).await.unwrap_or(false) {
                            st_bg.write().await.indexed_files += 1;
                        }
                    }
                }
                let mut s = st_bg.write().await;
                s.busy = false;
                s.phase = "ready".into();
                s.done_repos = total;
                s.current_repo.clear();
                s.embeddings = models_bg.embeddings_configured().await;
                info!("background indexing complete ({total} repos)");
            });
        }
    }

    spawn_project_scan(cfg.clone(), db.clone(), status.clone());

    if !cfg.git.watched_repos.is_empty() {
        let (c, d, m) = (cfg.clone(), db.clone(), model_hub.clone());
        tokio::spawn(async move {
            if let Err(err) = watcher::run_node_watcher(c, d, m).await {
                error!("watcher: {err}");
            }
        });
    }
    if cfg.git.watch_changes {
        let (c, d) = (cfg.clone(), db.clone());
        tokio::spawn(async move {
            if let Err(err) = watcher::run_tree_watcher(c, d).await {
                error!("tree watcher: {err}");
            }
        });
    }

    fn spawn_project_scan(
        cfg: Arc<AppConfig>,
        db: Arc<Storage>,
        status: Arc<tokio::sync::RwLock<web_ui::IndexStatus>>,
    ) {
        if cfg.git.project_roots.is_empty() {
            return;
        }
        tokio::spawn(async move {
            if matches!(cfg.node.mode, NodeMode::Node) {
                if let Some(url) = cfg.node.master_url.clone().filter(|s| !s.trim().is_empty()) {
                    match hub::list_public(&url).await {
                        Ok(remote) => {
                            for ch in remote {
                                let row = ChannelRow::from_proto(&ch);
                                if row.visibility != "public" {
                                    continue;
                                }
                                if let Err(err) = db.park_private_aside(&row.name).await {
                                    warn!("channel {}: {err}", row.name);
                                }
                                if let Err(err) = db
                                    .ensure_channel(&row.name, "public", &row.origin_node)
                                    .await
                                {
                                    warn!("channel {}: {err}", row.name);
                                }
                            }
                        }
                        Err(err) => warn!("public channel list: {err}"),
                    }
                }
            }
            let mut listed = Vec::new();
            for root in &cfg.git.project_roots {
                let path = root.path.clone();
                let visibility = root.visibility.clone();
                let dirs = tokio::task::spawn_blocking(move || {
                    git_sync::discover_project_dirs(std::path::Path::new(&path))
                })
                .await
                .unwrap_or_default();
                for (name, dir) in dirs {
                    listed.push((name, dir, visibility.clone()));
                }
            }
            let total = listed.len();
            {
                let mut s = status.write().await;
                s.busy = true;
                s.phase = "indexing".into();
                s.total_repos = total;
                s.done_repos = 0;
            }
            info!("scanning {total} project directories");
            for (idx, (name, dir, visibility)) in listed.into_iter().enumerate() {
                {
                    let mut s = status.write().await;
                    s.done_repos = idx;
                    s.current_repo = name.clone();
                }
                if storage::validate_channel_name(&name).is_err() {
                    warn!("skipping project {name}: unsupported channel name");
                    continue;
                }
                let channel_name = storage::checkout_channel(&db, &name)
                    .await
                    .unwrap_or_else(|_| name.clone());
                let vis = storage::normalize_visibility(&visibility).unwrap_or("private");
                if let Err(err) = db
                    .upsert_channel(&ChannelRow {
                        name: channel_name.clone(),
                        visibility: vis.into(),
                        namespace: channel_name.clone(),
                        origin_node: "project".into(),
                        context_namespaces: vec![channel_name.clone()],
                        updated_at_ms: 0,
                    })
                    .await
                {
                    warn!("project channel {name}: {err}");
                    continue;
                }
                let ns = channel_name.clone();
                let origin = cfg.node.id.clone();
                let files =
                    tokio::task::spawn_blocking(move || git_sync::scan_workdir(&dir, &ns, &origin))
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                        .unwrap_or_default();
                for e in files {
                    let _ = db.upsert_proto(&e, false).await;
                }
            }
            let mut s = status.write().await;
            s.busy = false;
            s.phase = "ready".into();
            s.done_repos = total;
            s.current_repo.clear();
            info!("project scan complete ({total} directories)");
        });
    }

    if let (Some(addr), Some(mat)) = (
        cfg.node
            .mesh_tls_addr
            .clone()
            .filter(|s| !s.trim().is_empty()),
        mtls.clone(),
    ) {
        match (
            addr.parse::<std::net::SocketAddr>(),
            mesh_tls::server_config(&mat),
        ) {
            (Ok(sock), Ok(tls_cfg)) => {
                let mesh_tls = axum_server::tls_rustls::RustlsConfig::from_config(tls_cfg);
                let mesh_app = web_ui::mesh_router(web.clone()).into_make_service();
                info!("mesh mutual TLS listening on https://{sock}");
                tokio::spawn(async move {
                    if let Err(err) = axum_server::bind_rustls(sock, mesh_tls)
                        .serve(mesh_app)
                        .await
                    {
                        error!("mesh TLS server stopped: {err}");
                    }
                });
            }
            (Err(err), _) => warn!("mesh TLS address {addr} is invalid: {err}"),
            (_, Err(err)) => warn!("mesh TLS disabled: {err}"),
        }
    }

    let addr = cfg.node.listen_addr.parse()?;
    let rpc = NodeRpcServer {
        cfg: cfg.clone(),
        db: db.clone(),
        hmac_key,
        peer_keys,
    };
    let mut grpc = Server::builder();
    if let Some(mat) = mtls {
        match mesh_tls::tonic_server(&mat) {
            Ok(tls) => {
                info!("gRPC mutual TLS on {}", cfg.node.listen_addr);
                grpc = grpc.tls_config(tls).context("gRPC TLS configuration")?;
            }
            Err(err) => warn!("gRPC staying plaintext, TLS material failed: {err}"),
        }
    } else {
        warn!("gRPC is plaintext; set mtls_ca_path, mtls_cert_path, and mtls_key_path to require client certificates");
    }
    let idle_loop = web.clone();
    tokio::spawn(async move {
        web_ui::idle_loop(idle_loop).await;
    });
    let knowledge_db = db.clone();
    let knowledge_cfg = cfg.clone();
    tokio::spawn(async move {
        knowledge::knowledge_loop(knowledge_db, knowledge_cfg).await;
    });
    let shutdown = web.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = idle::graceful_stamp(&shutdown.idle).await;
        std::process::exit(0);
    });
    #[cfg(unix)]
    {
        let shutdown = web.clone();
        tokio::spawn(async move {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("SIGTERM");
            term.recv().await;
            let _ = idle::graceful_stamp(&shutdown.idle).await;
            std::process::exit(0);
        });
    }
    grpc.add_service(ClusterServiceServer::new(rpc))
        .serve(addr)
        .await?;
    Ok(())
}

async fn actor_cli(args: &[String]) -> Result<()> {
    let url = std::env::var("XMESHD_URL").unwrap_or_else(|_| cli::default_url());
    let client = reqwest::Client::new();
    match args.first().map(String::as_str) {
        Some("invite") => {
            let name = flag(args, "--name").unwrap_or("device");
            let scope = flag(args, "--scope").unwrap_or("read,submit");
            let ttl = flag(args, "--ttl").unwrap_or("10m");
            let ttl_secs = parse_ttl(ttl);
            let resp = client
                .post(format!("{}/api/actor/invite", url.trim_end_matches('/')))
                .json(&serde_json::json!({"name": name, "scope": scope, "ttl_secs": ttl_secs}))
                .send()
                .await?;
            let text = resp.text().await?;
            println!("{text}");
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                if let (Some(invite), Some(claim)) =
                    (value["invite"].as_str(), value["claim"].as_str())
                {
                    println!("claim {claim} invite={invite}");
                }
            }
        }
        Some("revoke") => {
            let actor_id = args.get(1).context("xmeshd actor revoke <actor_id>")?;
            let resp = client
                .post(format!("{}/api/actor/revoke", url.trim_end_matches('/')))
                .json(&serde_json::json!({"actor_id": actor_id}))
                .send()
                .await?;
            println!("{}", resp.text().await?);
        }
        _ => bail!("usage: xmeshd actor invite --name NAME --scope read,submit --ttl 10m | xmeshd actor revoke <actor_id>"),
    }
    Ok(())
}

async fn coordinator_cli(args: &[String]) -> Result<()> {
    let url = std::env::var("XMESHD_URL").unwrap_or_else(|_| cli::default_url());
    let client = reqwest::Client::new();
    match args.first().map(String::as_str) {
        Some("transit") => {
            let mut from = String::new();
            let mut to = String::new();
            let mut channel = String::new();
            let mut thread = String::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--from" => {
                        from = args.get(i + 1).cloned().unwrap_or_default();
                        i += 2;
                    }
                    "--channel" => {
                        channel = args.get(i + 1).cloned().unwrap_or_default();
                        i += 2;
                    }
                    "--thread" => {
                        thread = args.get(i + 1).cloned().unwrap_or_default();
                        i += 2;
                    }
                    other if to.is_empty() => {
                        to = other.to_string();
                        i += 1;
                    }
                    _ => bail!("usage: xmeshd coordinator transit [--from <node>] [--channel <name>] [--thread <name>] <node>"),
                }
            }
            if to.is_empty() {
                bail!("usage: xmeshd coordinator transit [--from <node>] [--channel <name>] [--thread <name>] <node>");
            }
            let resp = client
                .post(format!(
                    "{}/api/internal/coordinator/transit",
                    url.trim_end_matches('/')
                ))
                .json(&serde_json::json!({
                    "to": to,
                    "from": from,
                    "channel": channel,
                    "thread": thread
                }))
                .send()
                .await?;
            println!("{}", resp.text().await?);
        }
        _ => bail!("usage: xmeshd coordinator transit [--from <node>] <node>"),
    }
    Ok(())
}

async fn peer_cli(args: &[String]) -> Result<()> {
    let url = std::env::var("XMESHD_URL").unwrap_or_else(|_| cli::default_url());
    let client = reqwest::Client::new();
    match args.first().map(String::as_str) {
        Some("release") => {
            let node = args.get(1).context("xmeshd peer release <node_id>")?;
            let resp = client
                .post(format!(
                    "{}/api/internal/peer-release",
                    url.trim_end_matches('/')
                ))
                .json(&serde_json::json!({"node": node}))
                .send()
                .await?;
            println!("{}", resp.text().await?);
        }
        _ => bail!("usage: xmeshd peer release <node_id>"),
    }
    Ok(())
}

async fn cron_tick_cli(args: &[String]) -> Result<()> {
    let schedule_id = flag(args, "--schedule-id").context("xmeshd cron-tick --schedule-id")?;
    let slot = flag(args, "--slot").unwrap_or("");
    let cfg = AppConfig::load("/etc/xmeshd/cluster.yaml", "/etc/xmeshd/local.yaml")?;
    let url = cli::default_url();
    let payload = serde_json::json!({ "schedule_id": schedule_id, "slot": slot });
    let body = serde_json::to_vec(&payload)?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()?;
    let ts = storage::now_ms();
    let mut req = client
        .post(format!(
            "{}/api/internal/cron/tick",
            url.trim_end_matches('/')
        ))
        .header("content-type", "application/json")
        .header("x-xmesh-node", &cfg.node.id)
        .body(body.clone());
    if let Some(path) = cfg.node.node_key_path.as_deref() {
        if let Some(key) = identity::key_from_file(std::path::Path::new(path)) {
            let sig = identity::sign(&key, &cfg.node.id, ts, &body);
            req = req
                .header("x-xmesh-ts", ts.to_string())
                .header("x-xmesh-sig", sig);
        }
    }
    match req.send().await {
        Ok(resp) => {
            if !resp.status().is_success() {
                tracing::warn!("cron-tick status {}", resp.status());
            }
            Ok(())
        }
        Err(err) => {
            tracing::warn!("cron-tick daemon is down: {err}");
            Ok(())
        }
    }
}

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|at| args.get(at + 1))
        .map(String::as_str)
}

fn parse_ttl(text: &str) -> u64 {
    if let Some(mins) = text.strip_suffix('m') {
        return mins.parse::<u64>().unwrap_or(10) * 60;
    }
    text.parse().unwrap_or(600)
}
