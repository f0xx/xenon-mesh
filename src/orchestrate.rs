//! Who may run a sub-agent.
//!
//! There is one scheduler, not a vote. Each daemon publishes how many agent
//! replies it is already running and which model ids it can serve. The hub
//! keeps those reports. A node with no hub is its own hub and uses the local
//! number only.
//!
//! A report older than 12 seconds is ignored. A host that still heartbeats
//! but has produced no token for 30 seconds is stalled and is skipped. The
//! scheduler sends the task to the least busy host that still has room and
//! that advertised the model. If nobody advertised it, the local daemon
//! accepts the task while it is under its own cap and is not stalled. A host
//! at its cap is a refusal. The supervisor is told and continues. Load is
//! in-flight replies, not GPU utilisation.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostLoad {
    pub node: String,
    pub inflight: u32,
    pub capacity: u32,
    pub models: Vec<String>,
    /// Roles this node is willing to take, with weights.
    #[serde(default)]
    pub roles: Vec<crate::roles::RoleWeight>,
    /// Channel, thread, and model of each reply this process is inside.
    #[serde(default)]
    pub active: Vec<String>,
    /// Last time a streamed token moved this process forward.
    #[serde(default)]
    pub progress_ms: i64,
    /// Heartbeats are arriving, and no token has arrived for `STALL_MS`.
    #[serde(default)]
    pub stalled: bool,
    pub updated_ms: i64,
    /// Model ids this node serves that the hub cannot call itself.
    #[serde(default)]
    pub exported: Vec<String>,
    /// Discovered windows for `exported` ids. Older peers omit the map.
    #[serde(default)]
    pub exported_windows: HashMap<String, u32>,
    #[serde(default)]
    pub coordinator_priority: u8,
    #[serde(default)]
    pub coordinator_epoch: u64,
    /// Overnight sleep announce. Older peers omit the field.
    #[serde(default)]
    pub suspended: bool,
    /// Last operator composer, browse, CLI, or MCP action. `None` blocks idle.
    #[serde(default)]
    pub last_operator_activity_ms: Option<u64>,
    /// Anonymized hourly usage deltas. Older peers omit the field.
    #[serde(default)]
    pub usage_rollups: Vec<crate::usage::UsageRollupDelta>,
}

pub fn admit(
    local_node: &str,
    local_inflight: u32,
    local_capacity: u32,
    model: &str,
    board: &[HostLoad],
    now_ms: i64,
) -> Result<String, String> {
    let fresh: Vec<&HostLoad> = board
        .iter()
        .filter(|host| now_ms.saturating_sub(host.updated_ms) < crate::journal::FRESH_MS)
        .filter(|host| host.capacity > 0)
        .collect();
    let owners: Vec<&&HostLoad> = fresh
        .iter()
        .filter(|host| host.models.iter().any(|id| id == model))
        .collect();
    if !owners.is_empty() {
        if let Some(best) = owners
            .iter()
            .filter(|host| !host.stalled && !host.suspended && host.inflight < host.capacity)
            .min_by_key(|host| host.inflight)
        {
            return Ok(best.node.clone());
        }
        if owners.iter().any(|host| host.stalled) {
            return Err(format!("every host offering `{model}` is stalled"));
        }
        return Err(format!("every host offering `{model}` is at capacity"));
    }
    if fresh
        .iter()
        .any(|host| host.node == local_node && host.stalled)
    {
        return Err(format!("{local_node} is stalled"));
    }
    if local_inflight >= local_capacity {
        Err(format!(
            "{local_node} is at capacity ({local_inflight}/{local_capacity})"
        ))
    } else {
        Ok(local_node.to_string())
    }
}

fn host_for<'a>(model: &str, board: &'a [HostLoad]) -> Option<&'a HostLoad> {
    let node = model.split('/').next().unwrap_or("");
    if let Some(host) = board.iter().find(|host| host.node == node) {
        return Some(host);
    }
    if let Some(host) = board
        .iter()
        .find(|host| host.exported.iter().any(|id| id == model))
    {
        return Some(host);
    }
    board
        .iter()
        .filter(|host| host.models.iter().any(|id| id == model))
        .min_by_key(|host| host.models.len())
}

/// True when a selected seat model is fresh, awake, and under its cap.
pub fn seat_ready(model: &str, board: &[HostLoad], now_ms: i64) -> bool {
    let Some(host) = host_for(model, board) else {
        return false;
    };
    now_ms.saturating_sub(host.updated_ms) < crate::journal::FRESH_MS
        && !host.stalled
        && !host.suspended
        && host.inflight < host.capacity
}

/// Keep waiting only while a selected model is fresh-busy or transiently stale.
pub fn seat_wait_alive(models: &[String], board: &[HostLoad], now_ms: i64) -> bool {
    models.iter().any(|model| {
        let Some(host) = host_for(model, board) else {
            return false;
        };
        if host.suspended {
            return false;
        }
        let age = now_ms.saturating_sub(host.updated_ms);
        if age > 30_000 {
            return false;
        }
        if age >= crate::journal::FRESH_MS {
            return true;
        }
        host.inflight >= host.capacity || host.stalled
    })
}

/// The next selected model with the same role whose host is fresh, moving, and under its cap.
pub fn spare<'a>(
    role: crate::roles::Role,
    failed: &str,
    selected: &'a [(String, crate::roles::Role)],
    board: &[HostLoad],
    now_ms: i64,
) -> Option<&'a str> {
    let mut best: Option<(&str, u32)> = None;
    for (model, seat) in selected {
        if *seat != role || model == failed {
            continue;
        }
        let Some(host) = host_for(model, board) else {
            continue;
        };
        if now_ms.saturating_sub(host.updated_ms) >= crate::journal::FRESH_MS
            || host.stalled
            || host.suspended
            || host.inflight >= host.capacity
        {
            continue;
        }
        if best
            .map(|(_, inflight)| host.inflight < inflight)
            .unwrap_or(true)
        {
            best = Some((model.as_str(), host.inflight));
        }
    }
    best.map(|(model, _)| model)
}

/// First line is `provider/model` when it contains a slash and no spaces.
/// The review turn a model actually sees. Prior replies are excerpts in this
/// message, because a small context window drops them when they are only
/// earlier turns.
#[allow(dead_code)]
pub fn debate_brief(
    model: &str,
    round: u32,
    max_rounds: u32,
    question: &str,
    prior: &[(String, String)],
) -> String {
    let mut text = format!(
        "{question}\n\n---\nPeer review round {round} of {max_rounds} as `{model}`.\n\
         The earlier replies are copied below. They are in this message.\n"
    );
    if prior.is_empty() {
        text.push_str("No earlier reply is in this thread yet.\n");
    }
    for (author, body) in prior
        .iter()
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let excerpt: String = body.chars().take(1200).collect();
        text.push_str(&format!("\n[{author}]\n{excerpt}\n"));
    }
    text.push_str(
        "\nPoint out a concrete bug, missing file, or wrong assumption in those replies.\n\
         If you agree with the latest shared solution, start with `CONSENSUS:`.\n\
         If the question needs a code change and you disagree, end with one ```diff fence \
         that applies to a file you were shown or that you read.\n",
    );
    text
}

pub fn parse_agent_task(body: &str) -> Option<(String, String)> {
    let mut lines = body.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    let (model, rest_first) = if let Some(rest) = first.strip_prefix("model:") {
        (rest.trim(), "")
    } else if first.contains('/') && !first.contains(' ') {
        (first, "")
    } else {
        return None;
    };
    if model.is_empty() || model.len() > 120 {
        return None;
    }
    let mut task = String::new();
    if !rest_first.is_empty() {
        task.push_str(rest_first);
    }
    for line in lines {
        if !task.is_empty() {
            task.push('\n');
        }
        task.push_str(line);
    }
    let task = task.trim();
    if task.is_empty() {
        return None;
    }
    Some((model.to_string(), task.chars().take(2_000).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(node: &str, inflight: u32, models: &[&str], age_ms: i64) -> HostLoad {
        HostLoad {
            node: node.into(),
            inflight,
            capacity: 2,
            models: models.iter().map(|m| (*m).to_string()).collect(),
            roles: Vec::new(),
            active: Vec::new(),
            progress_ms: 1_000_000 - age_ms,
            stalled: false,
            updated_ms: 1_000_000 - age_ms,
            exported: Vec::new(),
            exported_windows: HashMap::new(),
            coordinator_priority: 0,
            coordinator_epoch: 0,
            suspended: false,
            last_operator_activity_ms: Some(1_000_000),
            usage_rollups: Vec::new(),
        }
    }

    #[test]
    fn the_least_busy_advertised_host_wins() {
        let board = vec![
            host("huge", 1, &["huge/qwen"], 0),
            host("creative", 0, &["huge/qwen"], 0),
        ];
        let picked = admit("hub", 0, 4, "huge/qwen", &board, 1_000_000).unwrap();
        assert_eq!(picked, "creative");
    }

    #[test]
    fn a_full_host_is_refused_and_an_unknown_model_stays_local() {
        let board = vec![host("huge", 2, &["huge/qwen"], 0)];
        let err = admit("hub", 0, 4, "huge/qwen", &board, 1_000_000).unwrap_err();
        assert!(err.contains("capacity"), "{err}");
        let stale = vec![host("huge", 0, &["huge/qwen"], 15_000)];
        assert_eq!(
            admit("hub", 0, 4, "huge/qwen", &stale, 1_000_000).unwrap(),
            "hub"
        );
        assert!(admit("hub", 4, 4, "other/model", &[], 1_000_000).is_err());
    }

    #[test]
    fn a_catalog_host_does_not_own_another_nodes_seat() {
        let board = vec![
            host("hub", 0, &["creative/qwen", "hub/other", "hub/third"], 0),
            host("creative", 0, &["local/qwen"], 0),
        ];
        assert!(seat_ready("creative/qwen", &board, 1_000_000));
        let mut stale_hub = board;
        stale_hub[0].updated_ms = 1_000_000 - 40_000;
        assert!(seat_ready("creative/qwen", &stale_hub, 1_000_000));
    }

    #[test]
    fn a_suspended_host_is_not_seat_ready() {
        let mut board = vec![host("huge", 0, &["huge/qwen"], 0)];
        assert!(seat_ready("huge/qwen", &board, 1_000_000));
        board[0].suspended = true;
        assert!(!seat_ready("huge/qwen", &board, 1_000_000));
        assert!(!seat_wait_alive(&["huge/qwen".into()], &board, 1_000_000));
        board[0].suspended = false;
        board[0].inflight = 2;
        assert!(seat_wait_alive(&["huge/qwen".into()], &board, 1_000_000));
    }

    #[test]
    fn a_stalled_host_is_skipped_and_a_dead_spare_is_not_used() {
        let mut stalled = host("huge", 0, &["huge/qwen"], 0);
        stalled.stalled = true;
        let board = vec![stalled, host("creative", 1, &["creative/qwen"], 0)];
        assert_eq!(
            admit("hub", 0, 4, "huge/qwen", &board, 1_000_000).unwrap_err(),
            "every host offering `huge/qwen` is stalled"
        );
        let picked = admit("hub", 0, 4, "creative/qwen", &board, 1_000_000).unwrap();
        assert_eq!(picked, "creative");
        let selected = vec![
            ("huge/mesh-coder-7b".into(), crate::roles::Role::Coder),
            ("creative/mesh-coder".into(), crate::roles::Role::Coder),
        ];
        let mut loads = vec![
            host("huge", 0, &["huge/mesh-coder-7b"], 0),
            host("creative", 0, &["creative/mesh-coder"], 20_000),
        ];
        loads[0].stalled = true;
        assert!(spare(
            crate::roles::Role::Coder,
            "huge/mesh-coder-7b",
            &selected,
            &loads,
            1_000_000
        )
        .is_none());
        loads[1].updated_ms = 1_000_000;
        assert_eq!(
            spare(
                crate::roles::Role::Coder,
                "huge/mesh-coder-7b",
                &selected,
                &loads,
                1_000_000
            ),
            Some("creative/mesh-coder")
        );
    }

    #[test]
    fn a_review_turn_contains_the_earlier_reply_and_cuts_it() {
        let brief = debate_brief(
            "huge/mesh-coder-7b",
            1,
            2,
            "patch the parser",
            &[("creative/mesh-coder".into(), "x".repeat(2000))],
        );
        assert!(brief.contains("[creative/mesh-coder]"));
        assert!(brief.contains("```diff"));
        assert!(brief.len() < 2000);
    }

    #[test]
    fn an_agent_fence_splits_model_and_task() {
        let (model, task) = parse_agent_task("huge/qwen\ncheck the parser\n").unwrap();
        assert_eq!(model, "huge/qwen");
        assert_eq!(task, "check the parser");
        assert!(parse_agent_task("just a sentence").is_none());
    }
}
