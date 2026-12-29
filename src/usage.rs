//! Token telemetry, cost, budgets, and anonymized hourly rollups.

use crate::config::PricingSection;
use crate::storage::Storage;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tracing::warn;

pub const WRITER_CAP: usize = 256;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageEvent {
    pub event_uuid: String,
    pub ts_utc: i64,
    pub node_id: String,
    pub actor_id: String,
    pub channel_id: String,
    pub thread_id: String,
    pub project: String,
    pub seat: String,
    pub backend: String,
    pub model: String,
    pub turn_id: i64,
    pub tool_round: i32,
    pub prompt_tokens: u64,
    pub cached_prefill_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub is_estimated: bool,
    pub cost_usd_micros: i64,
    pub overlimit_action: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageRollupDelta {
    pub backend: String,
    pub model: String,
    pub hour_bucket_utc: i64,
    pub prompt_tokens: u64,
    pub cached_prefill_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub estimated_events: u64,
    pub exact_events: u64,
    pub cost_usd_micros: i64,
    pub event_batch_uuid: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UsageGroup {
    pub key: String,
    pub prompt_tokens: u64,
    pub cached_prefill_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub estimated_events: u64,
    pub exact_events: u64,
    pub cost_usd_micros: i64,
}

#[derive(Clone, Debug)]
pub struct TokenCounts {
    pub prompt_tokens: u64,
    pub cached_prefill_tokens: u64,
    pub completion_tokens: u64,
    pub estimated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BudgetAction {
    Allow,
    Warn,
    Downgrade(String),
    Block,
}

pub struct Ledger {
    tx: mpsc::Sender<UsageEvent>,
    dropped: AtomicU64,
    pending: Mutex<HashMap<(String, String, i64), UsageRollupDelta>>,
}

impl Ledger {
    pub fn start(db: Arc<Storage>) -> Arc<Self> {
        let (tx, mut rx) = mpsc::channel(WRITER_CAP);
        let ledger = Arc::new(Self {
            tx,
            dropped: AtomicU64::new(0),
            pending: Mutex::new(HashMap::new()),
        });
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                if let Err(err) = db.insert_usage_event(&event).await {
                    warn!("usage writer failed: {err}");
                }
            }
        });
        ledger
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn record(&self, event: UsageEvent) {
        self.note_pending(&event);
        if self.tx.try_send(event).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            warn!("usage_dropped_events");
        }
    }

    fn note_pending(&self, event: &UsageEvent) {
        let hour = hour_bucket_utc(event.ts_utc);
        let key = (event.backend.clone(), event.model.clone(), hour);
        let Ok(mut guard) = self.pending.lock() else {
            return;
        };
        let row = guard.entry(key).or_insert_with(|| UsageRollupDelta {
            backend: event.backend.clone(),
            model: event.model.clone(),
            hour_bucket_utc: hour,
            event_batch_uuid: fresh_id(),
            ..UsageRollupDelta::default()
        });
        row.prompt_tokens = row.prompt_tokens.saturating_add(event.prompt_tokens);
        row.cached_prefill_tokens = row
            .cached_prefill_tokens
            .saturating_add(event.cached_prefill_tokens);
        row.completion_tokens = row
            .completion_tokens
            .saturating_add(event.completion_tokens);
        row.total_tokens = row.total_tokens.saturating_add(event.total_tokens);
        row.cost_usd_micros = row.cost_usd_micros.saturating_add(event.cost_usd_micros);
        if event.is_estimated {
            row.estimated_events = row.estimated_events.saturating_add(1);
        } else {
            row.exact_events = row.exact_events.saturating_add(1);
        }
    }

    pub fn snapshot_rollups(&self) -> Vec<UsageRollupDelta> {
        self.pending
            .lock()
            .map(|guard| guard.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn mark_rollups_sent(&self, sent: &[UsageRollupDelta]) {
        let Ok(mut guard) = self.pending.lock() else {
            return;
        };
        for delta in sent {
            let key = (
                delta.backend.clone(),
                delta.model.clone(),
                delta.hour_bucket_utc,
            );
            if guard
                .get(&key)
                .is_some_and(|have| have.event_batch_uuid == delta.event_batch_uuid)
            {
                guard.remove(&key);
            }
        }
    }
}

pub fn now_utc() -> i64 {
    crate::storage::now_ms() / 1000
}

pub fn hour_bucket_utc(ts_utc: i64) -> i64 {
    ts_utc - ts_utc.rem_euclid(3600)
}

pub fn floor_hour(ts_utc: i64) -> i64 {
    hour_bucket_utc(ts_utc)
}

pub fn start_of_utc_day(now_utc: i64) -> i64 {
    now_utc - now_utc.rem_euclid(86400)
}

pub fn start_of_utc_month(now_utc: i64) -> i64 {
    let days = now_utc.div_euclid(86400);
    let (year, month, _) = civil_from_days(days);
    days_from_civil(year, month, 1) * 86400
}

pub fn window_bounds(window: &str, now_utc: i64) -> (i64, i64) {
    match window {
        "monthly" => (start_of_utc_month(now_utc), start_of_utc_month(now_utc)),
        "rolling_24h" | "24h" => (now_utc.saturating_sub(86400), floor_hour(now_utc - 86400)),
        "7d" => (
            now_utc.saturating_sub(7 * 86400),
            floor_hour(now_utc - 7 * 86400),
        ),
        "30d" => (
            now_utc.saturating_sub(30 * 86400),
            floor_hour(now_utc - 30 * 86400),
        ),
        _ => (start_of_utc_day(now_utc), start_of_utc_day(now_utc)),
    }
}

pub fn estimate_tokens(chars: usize) -> u64 {
    (chars as u64).div_ceil(4).max(1)
}

pub fn counts_or_estimate(
    prompt: u64,
    cached: u64,
    completion: u64,
    prompt_chars: usize,
    completion_chars: usize,
) -> TokenCounts {
    if prompt > 0 || completion > 0 {
        TokenCounts {
            prompt_tokens: prompt,
            cached_prefill_tokens: cached.min(prompt),
            completion_tokens: completion,
            estimated: false,
        }
    } else {
        let prompt_tokens = estimate_tokens(prompt_chars);
        TokenCounts {
            prompt_tokens,
            cached_prefill_tokens: 0,
            completion_tokens: estimate_tokens(completion_chars),
            estimated: true,
        }
    }
}

pub fn usage_from_gemini(v: &Value) -> Option<TokenCounts> {
    let usage = v.get("usageMetadata")?;
    let prompt = usage
        .get("promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion = usage
        .get("candidatesTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if prompt == 0 && completion == 0 {
        return None;
    }
    let cached = usage
        .get("cachedContentTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(TokenCounts {
        prompt_tokens: prompt,
        cached_prefill_tokens: cached.min(prompt),
        completion_tokens: completion,
        estimated: false,
    })
}

pub fn split_model(id: &str) -> (String, String) {
    match id.split_once('/') {
        Some((backend, model)) => (backend.to_string(), model.to_string()),
        None => ("local".into(), id.to_string()),
    }
}

pub fn glob_match(pattern: &str, value: &str) -> bool {
    glob_match_at(pattern.as_bytes(), value.as_bytes())
}

fn glob_match_at(pattern: &[u8], value: &[u8]) -> bool {
    match pattern.split_first() {
        None => value.is_empty(),
        Some((&b'*', rest)) => {
            glob_match_at(rest, value) || (!value.is_empty() && glob_match_at(pattern, &value[1..]))
        }
        Some((&ch, rest)) => value
            .split_first()
            .is_some_and(|(&got, tail)| got == ch && glob_match_at(rest, tail)),
    }
}

pub fn cost_usd_micros(
    pricing: &PricingSection,
    backend: &str,
    model: &str,
    counts: &TokenCounts,
) -> i64 {
    let key = format!("{backend}/{model}");
    let Some(rate) = pricing
        .rates
        .iter()
        .find(|rate| glob_match(&rate.pattern, &key) || glob_match(&rate.pattern, model))
    else {
        return 0;
    };
    let uncached = counts
        .prompt_tokens
        .saturating_sub(counts.cached_prefill_tokens);
    // Rates are USD per 1M tokens. One dollar is 1_000_000 micros, so the
    // per-million divisor cancels and the integer result is already micros.
    let micros = (uncached as f64) * rate.input_per_1m_usd
        + (counts.cached_prefill_tokens as f64) * rate.cached_prefill_per_1m_usd
        + (counts.completion_tokens as f64) * rate.output_per_1m_usd;
    micros.round() as i64
}

pub fn budget_action(
    pricing: &PricingSection,
    spent_usd_micros: i64,
    backend: &str,
    actor_id: &str,
    project: &str,
    explicit_model: bool,
) -> BudgetAction {
    let spent = spent_usd_micros as f64 / 1_000_000.0;
    for budget in &pricing.budgets {
        if !scope_matches(&budget.scope, backend, actor_id, project) {
            continue;
        }
        if spent < budget.limit_usd {
            continue;
        }
        return match budget.on_overlimit.as_str() {
            "block" => BudgetAction::Block,
            "downgrade" if !explicit_model && !budget.fallback_model.trim().is_empty() => {
                BudgetAction::Downgrade(budget.fallback_model.clone())
            }
            "downgrade" => BudgetAction::Warn,
            _ => BudgetAction::Warn,
        };
    }
    BudgetAction::Allow
}

fn scope_matches(scope: &str, backend: &str, actor_id: &str, project: &str) -> bool {
    if scope == "global" {
        return true;
    }
    if let Some(name) = scope.strip_prefix("backend:") {
        return name == backend;
    }
    if let Some(id) = scope.strip_prefix("actor:") {
        return id == actor_id;
    }
    if let Some(name) = scope.strip_prefix("project:") {
        return name == project;
    }
    false
}

pub fn fresh_id() -> String {
    let mut bytes = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut bytes))
        .is_ok();
    if !filled {
        let stamp = format!("{}:{}", now_utc(), crate::storage::now_ms());
        bytes.copy_from_slice(&blake3::hash(stamp.as_bytes()).as_bytes()[..16]);
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = (z - era * 146097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i32 + era as i32 * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u32;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era as i64 * 146097 + doe as i64 - 719468
}

pub async fn spent_for_budget(
    db: &Storage,
    pricing_scope: &str,
    window: &str,
    backend: &str,
    actor_id: &str,
    project: &str,
    coordinator: bool,
) -> Result<i64> {
    let now = now_utc();
    let (event_from, rollup_from) = window_bounds(window, now);
    if pricing_scope == "global" || pricing_scope.starts_with("backend:") {
        let events = db
            .sum_usage_events(
                event_from,
                None,
                None,
                backend_filter(pricing_scope, backend),
            )
            .await?;
        let rollups = if coordinator {
            db.sum_usage_rollups(rollup_from, backend_filter(pricing_scope, backend))
                .await?
        } else {
            0
        };
        return Ok(events.saturating_add(rollups));
    }
    if pricing_scope.starts_with("actor:") {
        return db
            .sum_usage_events(event_from, Some(actor_id), None, None)
            .await;
    }
    if pricing_scope.starts_with("project:") {
        return db
            .sum_usage_events(event_from, None, Some(project), None)
            .await;
    }
    Ok(0)
}

fn backend_filter<'a>(scope: &'a str, backend: &'a str) -> Option<&'a str> {
    if scope.starts_with("backend:") {
        Some(backend)
    } else {
        None
    }
}

pub async fn evaluate_budgets(
    db: &Storage,
    pricing: &PricingSection,
    backend: &str,
    actor_id: &str,
    project: &str,
    explicit_model: bool,
    coordinator: bool,
) -> Result<BudgetAction> {
    let mut worst = BudgetAction::Allow;
    for budget in &pricing.budgets {
        if !scope_matches(&budget.scope, backend, actor_id, project) {
            continue;
        }
        let spent = spent_for_budget(
            db,
            &budget.scope,
            &budget.window,
            backend,
            actor_id,
            project,
            coordinator,
        )
        .await?;
        let action = budget_action(
            &PricingSection {
                rates: Vec::new(),
                budgets: vec![budget.clone()],
            },
            spent,
            backend,
            actor_id,
            project,
            explicit_model,
        );
        worst = stricter(worst, action);
        if matches!(worst, BudgetAction::Block) {
            break;
        }
    }
    Ok(worst)
}

fn stricter(left: BudgetAction, right: BudgetAction) -> BudgetAction {
    match (&left, &right) {
        (BudgetAction::Block, _) | (_, BudgetAction::Block) => BudgetAction::Block,
        (BudgetAction::Downgrade(_), _) => left,
        (_, BudgetAction::Downgrade(_)) => right,
        (BudgetAction::Warn, _) | (_, BudgetAction::Warn) => BudgetAction::Warn,
        _ => BudgetAction::Allow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BudgetRule, PriceRate, PricingSection};

    #[test]
    fn cached_prefill_is_a_subset_and_cost_uses_three_rates() {
        let pricing = PricingSection {
            rates: vec![PriceRate {
                pattern: "gemini/*".into(),
                input_per_1m_usd: 1.0,
                cached_prefill_per_1m_usd: 0.25,
                output_per_1m_usd: 2.0,
            }],
            budgets: Vec::new(),
        };
        let counts = TokenCounts {
            prompt_tokens: 1_000_000,
            cached_prefill_tokens: 400_000,
            completion_tokens: 500_000,
            estimated: false,
        };
        assert_eq!(
            cost_usd_micros(&pricing, "gemini", "flash", &counts),
            600_000 + 100_000 + 1_000_000
        );
    }

    #[test]
    fn missing_counts_use_four_chars_per_token() {
        let counts = counts_or_estimate(0, 0, 0, 8, 4);
        assert!(counts.estimated);
        assert_eq!(counts.prompt_tokens, 2);
        assert_eq!(counts.completion_tokens, 1);
    }

    #[test]
    fn hour_and_rolling_windows_round_as_specified() {
        assert_eq!(hour_bucket_utc(3661), 3600);
        assert_eq!(start_of_utc_day(86400 + 10), 86400);
        let now = 1_704_067_200 + 90000; // 2024-01-01 plus a bit, then +25h
        let (events, rollups) = window_bounds("rolling_24h", now);
        assert_eq!(events, now - 86400);
        assert_eq!(rollups, floor_hour(now - 86400));
        assert_eq!(window_bounds("daily", now).0, start_of_utc_day(now));
        assert_eq!(window_bounds("monthly", now).0, start_of_utc_month(now));
    }

    #[test]
    fn gemini_usage_metadata_is_read() {
        let value = serde_json::json!({
            "usageMetadata": {
                "promptTokenCount": 12,
                "cachedContentTokenCount": 4,
                "candidatesTokenCount": 7
            }
        });
        let counts = usage_from_gemini(&value).unwrap();
        assert_eq!(counts.prompt_tokens, 12);
        assert_eq!(counts.cached_prefill_tokens, 4);
        assert_eq!(counts.completion_tokens, 7);
    }

    #[test]
    fn explicit_model_does_not_downgrade() {
        let pricing = PricingSection {
            rates: Vec::new(),
            budgets: vec![BudgetRule {
                scope: "global".into(),
                window: "daily".into(),
                limit_usd: 1.0,
                on_overlimit: "downgrade".into(),
                fallback_model: "ollama/qwen".into(),
            }],
        };
        assert_eq!(
            budget_action(&pricing, 2_000_000, "gemini", "a", "p", true),
            BudgetAction::Warn
        );
        assert_eq!(
            budget_action(&pricing, 2_000_000, "gemini", "a", "p", false),
            BudgetAction::Downgrade("ollama/qwen".into())
        );
    }

    #[test]
    fn older_host_load_omits_usage_rollups() {
        let raw = serde_json::json!({
            "node": "n",
            "inflight": 0,
            "capacity": 1,
            "models": [],
            "updated_ms": 1
        });
        let load: crate::orchestrate::HostLoad = serde_json::from_value(raw).unwrap();
        assert!(load.usage_rollups.is_empty());
    }
}
