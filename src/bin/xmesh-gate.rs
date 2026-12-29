//! Edge reverse proxy. Holds bearer tokens. Does not replace xmeshd.

#![allow(dead_code)]

#[path = "../actor.rs"]
mod actor;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
struct Gate {
    upstream: String,
    vault: PathBuf,
    tokens: Arc<Mutex<HashMap<String, Device>>>,
    client: reqwest::Client,
}

#[derive(Clone, Serialize, Deserialize)]
struct Device {
    actor_id: String,
    #[serde(default)]
    secret: String,
    scope: String,
}

#[derive(Default, Serialize, Deserialize)]
struct VaultFile {
    tokens: HashMap<String, Device>,
}

#[derive(Deserialize)]
struct ClaimBody {
    invite: String,
    #[serde(default)]
    pubkey: String,
    #[serde(default)]
    name: String,
}

pub fn allowed_path(path: &str) -> bool {
    actor::gate_allows(path)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn load_vault(path: &PathBuf) -> HashMap<String, Device> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<VaultFile>(&text).ok())
        .map(|file| file.tokens)
        .unwrap_or_default()
}

fn save_vault(path: &PathBuf, tokens: &HashMap<String, Device>) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body = serde_json::to_vec_pretty(&VaultFile {
        tokens: tokens.clone(),
    })
    .unwrap_or_default();
    let _ = std::fs::write(path, body);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

#[tokio::main]
async fn main() {
    let listen = std::env::var("XMESH_GATE_LISTEN").unwrap_or_else(|_| "127.0.0.1:9080".into());
    let upstream =
        std::env::var("XMESH_GATE_UPSTREAM").unwrap_or_else(|_| "http://127.0.0.1:8080".into());
    let vault = PathBuf::from(
        std::env::var("XMESH_GATE_VAULT")
            .unwrap_or_else(|_| "/var/lib/xmesh-gate/vault.json".into()),
    );
    let gate = Gate {
        upstream: upstream.trim_end_matches('/').to_string(),
        tokens: Arc::new(Mutex::new(load_vault(&vault))),
        vault,
        client: reqwest::Client::new(),
    };
    let poll = gate.clone();
    tokio::spawn(async move {
        poll_revoked(poll).await;
    });
    let app = Router::new()
        .route("/api/gate/claim", axum::routing::post(claim))
        .fallback(any(proxy))
        .with_state(gate);
    let addr: SocketAddr = listen.parse().expect("XMESH_GATE_LISTEN");
    let listener = tokio::net::TcpListener::bind(addr).await.expect("bind");
    axum::serve(listener, app).await.expect("serve");
}

fn poll_secs() -> u64 {
    std::env::var("XMESH_GATE_POLL_SECS")
        .ok()
        .and_then(|text| text.parse().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(5)
}

fn purge_revoked(tokens: &mut HashMap<String, Device>, revoked: &[String]) -> usize {
    let before = tokens.len();
    tokens.retain(|_, device| !revoked.iter().any(|actor_id| actor_id == &device.actor_id));
    before.saturating_sub(tokens.len())
}

async fn poll_revoked(gate: Gate) {
    let wait = std::time::Duration::from_secs(poll_secs());
    loop {
        let actor_ids: Vec<String> = gate
            .tokens
            .lock()
            .ok()
            .map(|tokens| {
                let mut ids: Vec<String> = tokens
                    .values()
                    .map(|device| device.actor_id.clone())
                    .collect();
                ids.sort();
                ids.dedup();
                ids
            })
            .unwrap_or_default();
        let mut revoked = Vec::new();
        for actor_id in actor_ids {
            let url = format!("{}/api/actor/{actor_id}", gate.upstream);
            let Ok(resp) = gate.client.get(url).send().await else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(value) = resp.json::<serde_json::Value>().await else {
                continue;
            };
            if value["revoked"].as_bool() == Some(true) {
                revoked.push(actor_id);
            }
        }
        if !revoked.is_empty() {
            if let Ok(mut tokens) = gate.tokens.lock() {
                if purge_revoked(&mut tokens, &revoked) > 0 {
                    save_vault(&gate.vault, &tokens);
                }
            }
        }
        tokio::time::sleep(wait).await;
    }
}

async fn claim(State(gate): State<Gate>, axum::Json(body): axum::Json<ClaimBody>) -> Response {
    let minted = body.pubkey.trim().is_empty();
    let (pubkey, secret) = if minted {
        actor::generate_keypair()
    } else {
        (body.pubkey.trim().to_string(), String::new())
    };
    if !actor::pubkey_ok(&pubkey) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let url = format!("{}/api/actor/claim", gate.upstream);
    let resp = match gate
        .client
        .post(url)
        .json(&serde_json::json!({
            "invite": body.invite,
            "pubkey": pubkey,
            "name": body.name,
        }))
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return (status, text).into_response();
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let Some(actor_id) = value["actor_id"].as_str() else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let scope = value["scope"].as_str().unwrap_or("read").to_string();
    let token = actor::fresh_invite();
    if let Ok(mut tokens) = gate.tokens.lock() {
        tokens.insert(
            token.clone(),
            Device {
                actor_id: actor_id.to_string(),
                secret,
                scope: scope.clone(),
            },
        );
        save_vault(&gate.vault, &tokens);
    }
    axum::Json(serde_json::json!({
        "token": token,
        "actor_id": actor_id,
        "scope": scope
    }))
    .into_response()
}

async fn proxy(State(gate): State<Gate>, req: Request<Body>) -> Response {
    let path = req.uri().path().to_string();
    if !allowed_path(&path) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let token = req
        .headers()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_string();
    let device = gate
        .tokens
        .lock()
        .ok()
        .and_then(|map| map.get(&token).cloned());
    let Some(device) = device else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let need = actor::scope_needed(req.method().as_str(), &path);
    if !actor::scopes_allow(&device.scope, need) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let query = req
        .uri()
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let url = format!("{}{}{}", gate.upstream, path, query);
    let method_name = req.method().as_str().to_string();
    let method =
        reqwest::Method::from_bytes(method_name.as_bytes()).unwrap_or(reqwest::Method::GET);
    let incoming = req.headers().clone();
    let body = axum::body::to_bytes(req.into_body(), 25 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let mut builder = gate.client.request(method, url).body(body.to_vec());
    if device.secret.is_empty() {
        let actor_id = incoming
            .get("x-xmesh-actor")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let ts = incoming
            .get("x-xmesh-actor-ts")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let nonce = incoming
            .get("x-xmesh-actor-nonce")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let sig = incoming
            .get("x-xmesh-actor-sig")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if actor_id != device.actor_id || !actor::headers_complete(actor_id, ts, nonce, sig) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        for name in [
            "x-xmesh-actor",
            "x-xmesh-actor-ts",
            "x-xmesh-actor-nonce",
            "x-xmesh-actor-sig",
        ] {
            if let Some(value) = incoming.get(name) {
                builder = builder.header(name, value);
            }
        }
    } else {
        let ts = now_ms();
        let nonce = actor::fresh_nonce();
        let canonical = actor::canonical(&device.actor_id, ts, &nonce, &method_name, &path, &body);
        let Ok(sig) = actor::sign(&device.secret, &canonical) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        builder = builder
            .header("x-xmesh-actor", &device.actor_id)
            .header("x-xmesh-actor-ts", ts.to_string())
            .header("x-xmesh-actor-nonce", nonce)
            .header("x-xmesh-actor-sig", sig);
    }
    match builder.send().await {
        Ok(mut resp) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let kind = resp.headers().get(reqwest::header::CONTENT_TYPE).cloned();
            let (tx, rx) =
                tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(32);
            tokio::spawn(async move {
                loop {
                    match resp.chunk().await {
                        Ok(Some(bytes)) => {
                            if tx.send(Ok(bytes)).await.is_err() {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
            });
            let mut out = Response::new(Body::from_stream(
                tokio_stream::wrappers::ReceiverStream::new(rx),
            ));
            *out.status_mut() = status;
            if let Some(kind) = kind {
                if let Ok(value) = axum::http::HeaderValue::from_bytes(kind.as_bytes()) {
                    out.headers_mut()
                        .insert(axum::http::header::CONTENT_TYPE, value);
                }
            }
            out
        }
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::allowed_path;

    #[test]
    fn the_gate_blocks_internal_and_mesh_routes() {
        assert!(allowed_path("/api/chat"));
        assert!(allowed_path("/v1/models"));
        assert!(allowed_path("/api/usage"));
        assert!(allowed_path("/api/cron/schedules"));
        assert!(!allowed_path("/api/internal/run-graph"));
        assert!(!allowed_path("/api/internal/cron/tick"));
        assert!(!allowed_path("/api/mesh/channels"));
        assert!(!allowed_path("/api/actor/invite"));
        assert!(!allowed_path("/api/actor/abc"));
    }

    #[test]
    fn a_revoked_actor_loses_every_matching_bearer() {
        let mut tokens = std::collections::HashMap::new();
        tokens.insert(
            "keep".into(),
            super::Device {
                actor_id: "alive".into(),
                secret: String::new(),
                scope: "read".into(),
            },
        );
        tokens.insert(
            "drop".into(),
            super::Device {
                actor_id: "gone".into(),
                secret: String::new(),
                scope: "read".into(),
            },
        );
        assert_eq!(super::purge_revoked(&mut tokens, &["gone".into()]), 1);
        assert!(tokens.contains_key("keep"));
        assert!(!tokens.contains_key("drop"));
    }
}
