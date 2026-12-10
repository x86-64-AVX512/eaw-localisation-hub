//! Codex rate-limit normalisation (`codex-review-usage.mjs`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewRateLimitWindow {
    pub name: String,
    pub remaining_percent: f64,
    pub duration_minutes: Option<i64>,
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewRateLimits {
    pub plan: Option<String>,
    pub limits: Vec<ReviewRateLimitWindow>,
}

pub fn review_rate_limits(payload: &Value) -> ReviewRateLimits {
    let summary = payload.get("rateLimits");
    let by_id = payload
        .get("rateLimitsByLimitId")
        .and_then(Value::as_object);
    let codex = by_id.and_then(|m| m.get("codex")).or(summary);

    let mut buckets: Vec<(&str, &Value)> = Vec::new();
    if let Some(c) = codex {
        buckets.push(("codex", c));
    }
    if let Some(map) = by_id {
        for (id, bucket) in map {
            if id != "codex" {
                buckets.push((id.as_str(), bucket));
            }
        }
    }

    let codex_limit_id = codex
        .and_then(|c| c.get("limitId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let mut limits = Vec::new();
    for (id, bucket) in buckets {
        if id != "codex" {
            if codex == Some(bucket) {
                continue;
            }
            if let Some(cid) = codex_limit_id
                && bucket.get("limitId").and_then(Value::as_str) == Some(cid)
            {
                continue;
            }
        }
        for key in ["primary", "secondary"] {
            let Some(window) = bucket.get(key) else {
                continue;
            };
            let Some(used) = window.get("usedPercent").and_then(Value::as_f64) else {
                continue;
            };
            if !used.is_finite() {
                continue;
            }
            let remaining = (100.0 - used).clamp(0.0, 100.0);
            let duration_minutes = window
                .get("windowDurationMins")
                .and_then(Value::as_i64)
                .filter(|&v| v > 0);
            let resets_at = window
                .get("resetsAt")
                .and_then(Value::as_i64)
                .filter(|&v| v > 0 && v < 8_640_000_000_000)
                .map(|v| v * 1000);
            let name = if id == "codex" {
                String::new()
            } else {
                bucket
                    .get("limitName")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id)
                    .to_owned()
            };
            limits.push(ReviewRateLimitWindow {
                name,
                remaining_percent: remaining,
                duration_minutes,
                resets_at,
            });
        }
    }

    let plan = codex
        .and_then(|c| c.get("planType"))
        .or_else(|| summary.and_then(|s| s.get("planType")))
        .and_then(Value::as_str)
        .map(str::to_owned);

    ReviewRateLimits { plan, limits }
}
