//! Optional Ed25519 actor identity.
//!
//! An unsigned request still acts as the node. A request that presents actor
//! headers must verify, or it is refused.

use anyhow::{bail, Context, Result};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

pub const SCOPE_READ: &str = "read";
pub const SCOPE_SUBMIT: &str = "submit";
pub const SCOPE_PROMOTE: &str = "promote";
pub const SCOPE_APPROVE: &str = "approve";

#[derive(Clone, Debug)]
pub struct ActorRow {
    pub actor_id: String,
    pub pubkey: String,
    pub display_name: String,
    pub added_by_sig: String,
    pub scopes: String,
    pub revoked: bool,
}

pub struct ReplayWindow {
    seen: Mutex<HashMap<String, i64>>,
}

impl ReplayWindow {
    pub fn new() -> Self {
        Self {
            seen: Mutex::new(HashMap::new()),
        }
    }

    pub fn accept(&self, nonce: &str, now_ms: i64) -> bool {
        let Ok(mut seen) = self.seen.lock() else {
            return false;
        };
        seen.retain(|_, ts| now_ms.saturating_sub(*ts) < 60_000);
        if nonce.is_empty() || seen.contains_key(nonce) {
            return false;
        }
        seen.insert(nonce.to_string(), now_ms);
        true
    }
}

pub fn pubkey_bytes(pubkey_hex: &str) -> Result<[u8; 32]> {
    let bytes = hex::decode(pubkey_hex.trim()).context("actor pubkey is not hex")?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("actor pubkey length"))
}

pub fn pubkey_ok(pubkey_hex: &str) -> bool {
    pubkey_bytes(pubkey_hex).is_ok()
}

pub fn actor_id_for(pubkey_hex: &str) -> String {
    match pubkey_bytes(pubkey_hex) {
        Ok(bytes) => blake3::hash(&bytes).to_hex().to_string(),
        Err(_) => blake3::hash(pubkey_hex.as_bytes()).to_hex().to_string(),
    }
}

#[allow(dead_code)]
pub fn generate_keypair() -> (String, String) {
    let signing = SigningKey::generate(&mut OsRng);
    let pubkey = hex::encode(signing.verifying_key().as_bytes());
    let secret = hex::encode(signing.to_bytes());
    (pubkey, secret)
}

#[allow(dead_code)]
pub fn sign(secret_hex: &str, body: &[u8]) -> Result<String> {
    let bytes = hex::decode(secret_hex).context("actor secret is not hex")?;
    let key_bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("actor secret length"))?;
    let signing = SigningKey::from_bytes(&key_bytes);
    Ok(hex::encode(signing.sign(body).to_bytes()))
}

pub fn verify(pubkey_hex: &str, body: &[u8], sig_hex: &str) -> Result<()> {
    let key = VerifyingKey::from_bytes(&pubkey_bytes(pubkey_hex)?).context("actor pubkey")?;
    let sig = hex::decode(sig_hex).context("actor signature is not hex")?;
    let sig_bytes: [u8; 64] = sig
        .try_into()
        .map_err(|_| anyhow::anyhow!("actor signature length"))?;
    key.verify(body, &Signature::from_bytes(&sig_bytes))
        .context("actor signature rejected")
}

pub fn canonical(
    actor_id: &str,
    ts_ms: i64,
    nonce: &str,
    method: &str,
    path: &str,
    body: &[u8],
) -> Vec<u8> {
    let digest = blake3::hash(body).to_hex().to_string();
    format!("{actor_id}\n{ts_ms}\n{nonce}\n{method}\n{path}\n{digest}").into_bytes()
}

pub fn scopes_allow(scopes: &str, need: &str) -> bool {
    scopes
        .split(',')
        .map(str::trim)
        .any(|scope| scope == need || scope == "ops")
}

pub fn parse_scopes(text: &str) -> String {
    let allowed: HashSet<&str> = [SCOPE_READ, SCOPE_SUBMIT, SCOPE_PROMOTE, SCOPE_APPROVE]
        .into_iter()
        .collect();
    let mut out = Vec::new();
    for part in text.split(',') {
        let scope = part.trim();
        if allowed.contains(scope) && !out.iter().any(|have| have == scope) {
            out.push(scope.to_string());
        }
    }
    if out.is_empty() {
        SCOPE_READ.into()
    } else {
        out.join(",")
    }
}

pub fn scope_needed(method: &str, path: &str) -> &'static str {
    if path.starts_with("/api/task/approve")
        || path.starts_with("/api/knowledge/reindex")
        || (path.starts_with("/api/knowledge/proposals/")
            && (path.ends_with("/approve") || path.ends_with("/reject")))
    {
        SCOPE_APPROVE
    } else if path.contains("promote") {
        SCOPE_PROMOTE
    } else if method.eq_ignore_ascii_case("GET")
        || path.starts_with("/api/events")
        || path.starts_with("/api/history")
    {
        SCOPE_READ
    } else {
        SCOPE_SUBMIT
    }
}

pub fn invite_hash(code: &str) -> String {
    blake3::hash(code.as_bytes()).to_hex().to_string()
}

pub fn fresh_invite() -> String {
    let mut bytes = [0u8; 24];
    rand::RngCore::fill_bytes(&mut OsRng, &mut bytes);
    hex::encode(bytes)
}

#[allow(dead_code)]
pub fn fresh_nonce() -> String {
    let mut bytes = [0u8; 16];
    rand::RngCore::fill_bytes(&mut OsRng, &mut bytes);
    hex::encode(bytes)
}

#[allow(dead_code)]
pub fn gate_allows(path: &str) -> bool {
    if path.starts_with("/api/internal/")
        || path.starts_with("/api/mesh/")
        || path == "/api/actor/invite"
        || path == "/api/actor/revoke"
        || path == "/api/actor/claim"
        || path.starts_with("/api/actor/")
    {
        return false;
    }
    path == "/" || path.starts_with("/api/") || path.starts_with("/v1/")
}

pub fn check_skew(ts_ms: i64, now_ms: i64) -> Result<()> {
    if now_ms.abs_diff(ts_ms) > 30_000 {
        bail!("actor timestamp skew");
    }
    Ok(())
}

pub fn headers_complete(actor: &str, ts: &str, nonce: &str, sig: &str) -> bool {
    !actor.is_empty() && !ts.is_empty() && !nonce.is_empty() && !sig.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signed_actor_request_verifies_and_a_replay_nonce_does_not() {
        let (pubkey, secret) = generate_keypair();
        let actor = actor_id_for(&pubkey);
        assert_eq!(
            actor,
            blake3::hash(&pubkey_bytes(&pubkey).unwrap())
                .to_hex()
                .to_string()
        );
        let body = canonical(&actor, 1_000, "n1", "POST", "/api/chat", b"{}");
        let sig = sign(&secret, &body).unwrap();
        verify(&pubkey, &body, &sig).unwrap();
        assert!(verify(&pubkey, b"other", &sig).is_err());
        let window = ReplayWindow::new();
        assert!(window.accept("n1", 1_000));
        assert!(!window.accept("n1", 1_100));
        assert!(scopes_allow("read,submit", "submit"));
        assert!(!scopes_allow("read", "approve"));
        assert_eq!(parse_scopes("submit,approve,nope"), "submit,approve");
        assert_eq!(scope_needed("GET", "/api/history"), "read");
        assert_eq!(scope_needed("POST", "/api/chat"), "submit");
        assert_eq!(scope_needed("POST", "/api/task/approve"), "approve");
        assert_eq!(
            scope_needed("POST", "/api/knowledge/proposals/p1/approve"),
            "approve"
        );
        assert_eq!(
            scope_needed("POST", "/api/knowledge/proposals/p1/reject"),
            "approve"
        );
        assert_eq!(scope_needed("POST", "/api/knowledge/reindex"), "approve");
        assert_eq!(scope_needed("GET", "/api/knowledge/search"), "read");
        assert_eq!(scope_needed("POST", "/api/knowledge/proposals"), "submit");
        assert!(gate_allows("/api/chat"));
        assert!(gate_allows("/api/usage"));
        assert!(gate_allows("/api/cron/schedules"));
        assert!(!gate_allows("/api/internal/run-graph"));
        assert!(!gate_allows("/api/internal/cron/tick"));
        assert!(!gate_allows("/api/mesh/channels"));
        assert!(!gate_allows("/api/actor/invite"));
        assert!(!gate_allows("/api/actor/abc"));
        assert!(!headers_complete("a", "1", "n", ""));
        assert!(pubkey_ok(&pubkey));
        assert!(!pubkey_ok("abcd"));
    }
}
