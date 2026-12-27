//! Row-level trust. `None` keeps the channel baseline from DR-61.

use crate::roles::{channel_mode, trust_tier, ChannelMode};

/// Effective tier for one stored row. `NULL` keeps channel inference.
pub fn effective_tier(channel: &str, row_tier: Option<u8>) -> u8 {
    row_tier.unwrap_or_else(|| trust_tier(channel))
}

/// Production `IrContext` and preference export skip Tier 0 and Tier 1.
/// A `dream/*` diff stays a review artifact until Approve.
pub fn production_visible(channel: &str, row_tier: Option<u8>) -> bool {
    effective_tier(channel, row_tier) >= 2
}

/// Debate channels, including exact `free`, stay out of repository context.
pub fn skips_repo_context(channel: &str) -> bool {
    channel_mode(channel) == ChannelMode::Debate
}

/// Drop Tier 0 and Tier 1 rows from a production prompt.
pub fn keep_production(channel: &str, entries: &mut Vec<crate::retrieve::PromptEntry>) {
    entries.retain(|entry| production_visible(channel, entry.trust_tier));
}

/// Promote may lift a Tier 0 note. A code diff still needs Approve.
pub fn promote_allowed(row_tier: Option<u8>, content: &str) -> Result<(), &'static str> {
    if looks_like_diff(content) {
        return Err("a code diff needs Approve");
    }
    match row_tier {
        Some(0) | None => Ok(()),
        Some(1) => Err("a Tier 1 row needs Approve"),
        Some(2) | Some(3) => Err("already promoted"),
        Some(_) => Err("unknown trust tier"),
    }
}

pub fn looks_like_diff(content: &str) -> bool {
    let text = content.trim_start();
    text.contains("```diff")
        || text.starts_with("diff --git ")
        || text.starts_with("--- ")
        || text.contains("\n+++ ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_keeps_channel_inference() {
        assert_eq!(effective_tier("free", None), 0);
        assert_eq!(effective_tier("free/lounge", None), 0);
        assert_eq!(effective_tier("xenon-mesh", None), 2);
        assert!(production_visible("xenon-mesh", None));
        assert!(!production_visible("free", None));
        assert!(!production_visible("xenon-mesh", Some(0)));
        assert!(!production_visible("xenon-mesh", Some(1)));
        assert!(production_visible("xenon-mesh", Some(2)));
    }

    #[test]
    fn promote_refuses_a_diff_and_tier_one() {
        assert!(promote_allowed(Some(0), "keep the lease at 12s").is_ok());
        assert!(promote_allowed(Some(0), "```diff\n+fn x() {}\n```").is_err());
        assert!(promote_allowed(Some(1), "verified note").is_err());
        assert!(skips_repo_context("free"));
        assert!(skips_repo_context("free/lounge"));
        assert!(!skips_repo_context("xenon-mesh"));
    }
}
