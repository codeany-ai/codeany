//! Agent usage (tokens, estimated API cost) and live quota limits.
//!
//! Data is collected per machine so both local and remote devices can report
//! their own enabled agents' activity:
//! - Native session logs for Codex, Claude Code, Antigravity, Gemini CLI,
//!   OpenCode, and Pi (scanning both the user's home and agl's isolated agent
//!   directories under `$AGL_HOME/agents/<agent>`).
//! - CodeAny's own thread `TurnUsage` records as a fallback for any enabled
//!   agent without native log events (custom agents, Cursor, Kimi, etc.).
//! - Live subscription quota / rate-limit windows for Codex (ChatGPT backend
//!   API with local rollout JSONL fallback), Claude Code (Anthropic OAuth
//!   usage API), and Gemini CLI (Cloud Code Assist quota API).

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{BufRead as _, BufReader},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, UNIX_EPOCH},
};

use chrono::{DateTime, Datelike as _, Local, TimeZone as _, Timelike as _, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::threads::{ChatItem, Thread};

/// Maximum age of files scanned when collecting usage (90 days + 1 day buffer).
const MAX_SCAN_AGE_SECS: i64 = 91 * 24 * 60 * 60;
const LIMIT_HTTP_TIMEOUT: Duration = Duration::from_secs(8);

/// Time window shown in the Cost and Tokens views.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UsageRange {
    #[default]
    Past24h,
    Days7,
    Days30,
    Days90,
}

impl UsageRange {
    pub const ALL: [UsageRange; 4] = [
        UsageRange::Past24h,
        UsageRange::Days7,
        UsageRange::Days30,
        UsageRange::Days90,
    ];

    pub fn label(self) -> &'static str {
        match self {
            UsageRange::Past24h => "Past 24h",
            UsageRange::Days7 => "7 days",
            UsageRange::Days30 => "30 days",
            UsageRange::Days90 => "90 days",
        }
    }

    pub fn is_hourly(self) -> bool {
        matches!(self, UsageRange::Past24h)
    }

    pub fn days(self) -> i64 {
        match self {
            UsageRange::Past24h => 1,
            UsageRange::Days7 => 7,
            UsageRange::Days30 => 30,
            UsageRange::Days90 => 90,
        }
    }
}

/// One model turn / API request with token counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageEvent {
    /// Unix timestamp in seconds.
    pub timestamp: i64,
    /// Canonical agent id (`codex`, `claude`, `antigravity`, `gemini`, ...).
    pub agent: String,
    /// Model id reported by the agent (or `"unknown"`).
    pub model: String,
    /// Native session or thread identifier for session counting.
    pub session_id: String,
    /// Input tokens billed at full rate (excluding cache read & write).
    pub uncached_input: u64,
    /// Input tokens read from prompt cache.
    pub cache_read: u64,
    /// Input tokens written to prompt cache.
    pub cache_write: u64,
    /// Output (and reasoning/thinking) tokens.
    pub output: u64,
}

impl UsageEvent {
    pub fn total_tokens(&self) -> u64 {
        self.uncached_input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .saturating_add(self.output)
    }
}

/// One quota / rate-limit window for a provider (e.g. Session 5h, Weekly 7d).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LimitWindow {
    /// Human-readable label (`Session`, `Weekly`, `Weekly · Sonnet`, ...).
    pub label: String,
    /// Percentage remaining (`0.0..=100.0`).
    pub remaining_pct: f64,
    /// Percentage used (`0.0..=100.0`).
    pub used_pct: f64,
    /// Unix timestamp (seconds) when the window resets, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
    /// Length of the rolling/fixed quota window in seconds, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_secs: Option<u64>,
    /// Optional trailing detail (such as credit balance or extra usage).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<String>,
}

impl LimitWindow {
    /// Expected remaining percentage (`0.0..=100.0`) under uniform usage
    /// across the window, used to draw the pace marker tick.
    pub fn expected_remaining_pct(&self, now: i64) -> Option<f64> {
        let resets_at = self.resets_at?;
        let window = self.window_secs? as f64;
        if window <= 0.0 {
            return None;
        }
        let secs_left = (resets_at - now).max(0) as f64;
        Some(((secs_left / window) * 100.0).clamp(0.0, 100.0))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LimitStatus {
    Ok,
    Unavailable(String),
    Unsupported,
}

/// Live quota / rate-limit state for one agent on one device.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderLimits {
    pub agent: String,
    pub windows: Vec<LimitWindow>,
    pub status: LimitStatus,
}

/// Complete usage & limits payload collected on one device.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DeviceUsageSnapshot {
    /// `None` for the local device, `Some(device_id)` for a remote device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    pub device_name: String,
    pub events: Vec<UsageEvent>,
    pub limits: Vec<ProviderLimits>,
    pub collected_at: i64,
}

// ---- Model Pricing ----------------------------------------------------------

/// Per-million-token API list prices in USD.
#[derive(Clone, Copy, Debug)]
pub struct ModelPricing {
    pub input_per_m: f64,
    pub cache_read_per_m: f64,
    pub cache_write_per_m: f64,
    pub output_per_m: f64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CostBreakdown {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
    /// Estimated USD saved vs paying full input price for cached reads.
    pub cache_savings: f64,
}

impl CostBreakdown {
    pub fn total(&self) -> f64 {
        self.input + self.cache_read + self.cache_write + self.output
    }

    pub fn add(&mut self, other: CostBreakdown) {
        self.input += other.input;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.output += other.output;
        self.cache_savings += other.cache_savings;
    }
}

/// Look up list API pricing (USD per 1M tokens) for a model name.
/// Returns `None` for unpriced / internal models so the UI labels them `Unpriced`.
pub fn model_pricing(model: &str) -> Option<ModelPricing> {
    let raw = model.trim().to_ascii_lowercase();
    if raw.is_empty() || raw == "unknown" {
        return None;
    }
    // Strip provider prefixes like `anthropic/`, `openai/`, `google/`, `models/`.
    let m = raw
        .rsplit('/')
        .next()
        .unwrap_or(&raw)
        .trim_start_matches("models/");

    // Internal / opaque Antigravity / preview identifiers with no public list price.
    if m.starts_with("antigravity-model-") {
        return None;
    }

    let p = |input: f64, cache_read: f64, cache_write: f64, output: f64| ModelPricing {
        input_per_m: input,
        cache_read_per_m: cache_read,
        cache_write_per_m: cache_write,
        output_per_m: output,
    };

    // Anthropic Claude models
    if m.contains("claude") {
        if m.contains("opus-4-6") || m.contains("opus-4.6") || m.contains("opus-4-5") || m.contains("opus-4.5") {
            return Some(p(5.0, 0.50, 6.25, 25.0));
        }
        if m.contains("opus") {
            return Some(p(15.0, 1.50, 18.75, 75.0));
        }
        if m.contains("haiku-4-5") || m.contains("haiku-4.5") {
            return Some(p(1.0, 0.10, 1.25, 5.0));
        }
        if m.contains("haiku") {
            return Some(p(0.80, 0.08, 1.0, 4.0));
        }
        // Sonnet 3.5 / 3.7 / 4 / 4.5 / 4.6
        return Some(p(3.0, 0.30, 3.75, 15.0));
    }

    // OpenAI / Codex models
    if m.starts_with("gpt-6") {
        if m.contains("mini") || m.contains("nano") {
            return Some(p(0.50, 0.05, 0.50, 3.0));
        }
        return Some(p(3.0, 0.30, 3.0, 18.0));
    }
    if m.starts_with("gpt-5.4") || m.starts_with("gpt-5-4") {
        if m.contains("mini") {
            return Some(p(0.75, 0.075, 0.75, 4.50));
        }
        if m.contains("nano") {
            return Some(p(0.20, 0.02, 0.20, 1.25));
        }
        if m.contains("pro") {
            return Some(p(30.0, 3.0, 30.0, 180.0));
        }
        return Some(p(2.50, 0.25, 2.50, 15.0));
    }
    if m.starts_with("gpt-5.3") || m.starts_with("gpt-5.2") {
        if m.contains("spark") || m.contains("mini") {
            return Some(p(0.40, 0.04, 0.40, 2.0));
        }
        return Some(p(1.75, 0.175, 1.75, 14.0));
    }
    if m.starts_with("gpt-5.1") || m.starts_with("gpt-5") || m.contains("codex") {
        if m.contains("nano") {
            return Some(p(0.05, 0.005, 0.05, 0.40));
        }
        if m.contains("mini") {
            return Some(p(0.25, 0.025, 0.25, 2.0));
        }
        return Some(p(1.25, 0.125, 1.25, 10.0));
    }
    if m.starts_with("gpt-4.1") {
        if m.contains("nano") {
            return Some(p(0.10, 0.025, 0.10, 0.40));
        }
        if m.contains("mini") {
            return Some(p(0.40, 0.10, 0.40, 1.60));
        }
        return Some(p(2.0, 0.50, 2.0, 8.0));
    }
    if m.starts_with("gpt-4o") {
        if m.contains("mini") {
            return Some(p(0.15, 0.075, 0.15, 0.60));
        }
        return Some(p(2.50, 1.25, 2.50, 10.0));
    }
    if m.starts_with("o3") {
        if m.contains("mini") {
            return Some(p(1.10, 0.275, 1.10, 4.40));
        }
        return Some(p(2.0, 0.50, 2.0, 8.0));
    }
    if m.starts_with("o4-mini") {
        return Some(p(1.10, 0.275, 1.10, 4.40));
    }

    // Google Gemini / Antigravity Gemini models
    if m.contains("gemini") {
        if m.contains("flash-lite") {
            return Some(p(0.10, 0.01, 0.10, 0.40));
        }
        if m.contains("flash") {
            return Some(p(0.30, 0.03, 0.30, 2.50));
        }
        if m.contains("gemini-3") || m.contains("gemini-4") {
            return Some(p(2.0, 0.20, 2.0, 12.0));
        }
        // gemini-2.5-pro and similar
        return Some(p(1.25, 0.125, 1.25, 10.0));
    }

    // Kimi / Moonshot
    if m.contains("kimi") || m.contains("moonshot") {
        return Some(p(0.60, 0.15, 0.60, 2.50));
    }

    // DeepSeek
    if m.contains("deepseek") {
        if m.contains("r1") || m.contains("reasoner") {
            return Some(p(0.55, 0.14, 0.55, 2.19));
        }
        return Some(p(0.27, 0.07, 0.27, 1.10));
    }

    // xAI Grok
    if m.contains("grok") {
        if m.contains("mini") || m.contains("fast") {
            return Some(p(0.30, 0.075, 0.30, 0.50));
        }
        return Some(p(3.0, 0.75, 3.0, 15.0));
    }

    None
}

pub fn event_cost(ev: &UsageEvent) -> Option<CostBreakdown> {
    let price = model_pricing(&ev.model)?;
    let per_m = 1_000_000.0;
    let input = (ev.uncached_input as f64 / per_m) * price.input_per_m;
    let cache_read = (ev.cache_read as f64 / per_m) * price.cache_read_per_m;
    let cache_write = (ev.cache_write as f64 / per_m) * price.cache_write_per_m;
    let output = (ev.output as f64 / per_m) * price.output_per_m;
    let cache_savings =
        (ev.cache_read as f64 / per_m) * (price.input_per_m - price.cache_read_per_m).max(0.0);
    Some(CostBreakdown { input, cache_read, cache_write, output, cache_savings })
}

// ---- Aggregation ------------------------------------------------------------

/// Aggregated metrics for one provider (agent).
#[derive(Clone, Debug, Default)]
pub struct ProviderSummary {
    pub agent: String,
    pub cost: CostBreakdown,
    pub uncached_input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    /// Per-bucket cost series (same length as `AggregatedUsage::buckets`).
    pub cost_series: Vec<f64>,
    /// Per-bucket processed tokens series.
    pub token_series: Vec<u64>,
}

impl ProviderSummary {
    pub fn total_tokens(&self) -> u64 {
        self.uncached_input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
            .saturating_add(self.output)
    }
}

/// One row in Breakdown by Model.
#[derive(Clone, Debug)]
pub struct ModelRow {
    pub agent: String,
    pub model: String,
    pub cost: Option<f64>,
    pub tokens: u64,
}

/// One time bucket (hour for 24h, day for 7d/30d/90d).
#[derive(Clone, Debug)]
pub struct TimeBucket {
    pub label: String,
    pub short_label: String,
    pub cost: f64,
    pub tokens: u64,
}

/// Aggregated dashboard view computed from snapshots for a filter & range.
#[derive(Clone, Debug, Default)]
pub struct AggregatedUsage {
    pub range: UsageRange,
    pub total_cost: CostBreakdown,
    pub total_sessions: usize,
    pub total_tokens: u64,
    pub cached_input: u64,
    pub uncached_input: u64,
    pub cache_write: u64,
    pub output: u64,
    pub providers: Vec<ProviderSummary>,
    pub buckets: Vec<TimeBucket>,
    pub models: Vec<ModelRow>,
}

/// Aggregate raw usage snapshots into dashboard metrics.
pub fn aggregate_usage(
    snapshots: &[DeviceUsageSnapshot],
    device_filter: Option<&str>, // None = All devices, Some("") = Local, Some(id) = Remote id
    enabled_agents: &[String],
    provider_filter: Option<&str>,
    range: UsageRange,
    now_ts: i64,
) -> AggregatedUsage {
    // Canonical base ids of enabled agents (preserve order, deduplicate).
    let mut allowed_order: Vec<String> = Vec::new();
    let mut allowed_set: HashSet<String> = HashSet::new();
    for a in enabled_agents {
        let base = canonical_agent_id(a);
        if allowed_set.insert(base.clone()) {
            allowed_order.push(base);
        }
    }

    let (bucket_starts, bucket_width) = build_buckets(range, now_ts);
    let n_buckets = bucket_starts.len();
    let window_start = bucket_starts.first().copied().unwrap_or(now_ts - 86400);
    let window_end = bucket_starts.last().copied().unwrap_or(now_ts) + bucket_width;

    let mut total_cost = CostBreakdown::default();
    let mut total_sessions_set: HashSet<(String, String, String)> = HashSet::new();
    let mut total_tokens: u64 = 0;
    let mut cached_input: u64 = 0;
    let mut uncached_input: u64 = 0;
    let mut cache_write: u64 = 0;
    let mut output: u64 = 0;

    struct ProviderAcc {
        cost: CostBreakdown,
        uncached_input: u64,
        cache_read: u64,
        cache_write: u64,
        output: u64,
        cost_series: Vec<f64>,
        token_series: Vec<u64>,
    }

    let mut by_provider: HashMap<String, ProviderAcc> = HashMap::new();
    struct ModelAcc {
        agent: String,
        model: String,
        priced: bool,
        cost: f64,
        tokens: u64,
    }
    let mut by_model: HashMap<(String, String), ModelAcc> = HashMap::new();

    let mut bucket_costs = vec![0.0f64; n_buckets];
    let mut bucket_tokens = vec![0u64; n_buckets];

    for snap in snapshots {
        if let Some(filter) = device_filter {
            let snap_key = snap.device_id.as_deref().unwrap_or("");
            if snap_key != filter {
                continue;
            }
        }
        let dev_key = snap.device_id.clone().unwrap_or_default();
        for ev in &snap.events {
            if ev.timestamp < window_start || ev.timestamp >= window_end {
                continue;
            }
            let base = canonical_agent_id(&ev.agent);
            if !allowed_set.is_empty() && !allowed_set.contains(&base) {
                continue;
            }
            if let Some(pf) = provider_filter
                && canonical_agent_id(pf) != base
            {
                continue;
            }

            let bucket_idx = ((ev.timestamp - window_start) / bucket_width)
                .clamp(0, n_buckets.saturating_sub(1) as i64) as usize;

            let ev_tokens = ev.total_tokens();
            let ev_cost = event_cost(ev);

            if let Some(c) = ev_cost {
                total_cost.add(c);
                bucket_costs[bucket_idx] += c.total();
            }
            total_tokens = total_tokens.saturating_add(ev_tokens);
            cached_input = cached_input.saturating_add(ev.cache_read);
            uncached_input = uncached_input.saturating_add(ev.uncached_input);
            cache_write = cache_write.saturating_add(ev.cache_write);
            output = output.saturating_add(ev.output);

            bucket_tokens[bucket_idx] = bucket_tokens[bucket_idx].saturating_add(ev_tokens);
            total_sessions_set.insert((dev_key.clone(), base.clone(), ev.session_id.clone()));

            let pacc = by_provider.entry(base.clone()).or_insert_with(|| ProviderAcc {
                cost: CostBreakdown::default(),
                uncached_input: 0,
                cache_read: 0,
                cache_write: 0,
                output: 0,
                cost_series: vec![0.0; n_buckets],
                token_series: vec![0; n_buckets],
            });
            if let Some(c) = ev_cost {
                pacc.cost.add(c);
                pacc.cost_series[bucket_idx] += c.total();
            }
            pacc.uncached_input = pacc.uncached_input.saturating_add(ev.uncached_input);
            pacc.cache_read = pacc.cache_read.saturating_add(ev.cache_read);
            pacc.cache_write = pacc.cache_write.saturating_add(ev.cache_write);
            pacc.output = pacc.output.saturating_add(ev.output);
            pacc.token_series[bucket_idx] = pacc.token_series[bucket_idx].saturating_add(ev_tokens);

            let macc = by_model
                .entry((base.clone(), ev.model.clone()))
                .or_insert_with(|| ModelAcc {
                    agent: base.clone(),
                    model: ev.model.clone(),
                    priced: false,
                    cost: 0.0,
                    tokens: 0,
                });
            if let Some(c) = ev_cost {
                macc.priced = true;
                macc.cost += c.total();
            }
            macc.tokens = macc.tokens.saturating_add(ev_tokens);
        }
    }

    // Build provider summaries: include every enabled agent that either has usage
    // or is explicitly selected; sort by cost desc then tokens desc.
    let mut providers: Vec<ProviderSummary> = by_provider
        .into_iter()
        .map(|(agent, acc)| ProviderSummary {
            agent,
            cost: acc.cost,
            uncached_input: acc.uncached_input,
            cache_read: acc.cache_read,
            cache_write: acc.cache_write,
            output: acc.output,
            cost_series: acc.cost_series,
            token_series: acc.token_series,
        })
        .collect();

    // Also include enabled agents with 0 usage when showing all providers (up to all enabled)
    // so the user sees every enabled agent clearly in the summary list.
    for agent in &allowed_order {
        if let Some(pf) = provider_filter
            && canonical_agent_id(pf) != *agent
        {
            continue;
        }
        if !providers.iter().any(|p| p.agent == *agent) {
            providers.push(ProviderSummary {
                agent: agent.clone(),
                cost_series: vec![0.0; n_buckets],
                token_series: vec![0; n_buckets],
                ..Default::default()
            });
        }
    }

    providers.sort_by(|a, b| {
        b.cost
            .total()
            .partial_cmp(&a.cost.total())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.total_tokens().cmp(&a.total_tokens()))
            .then_with(|| a.agent.cmp(&b.agent))
    });

    let buckets: Vec<TimeBucket> = bucket_starts
        .into_iter()
        .enumerate()
        .map(|(i, ts)| {
            let (label, short_label) = format_bucket_label(range, ts);
            TimeBucket {
                label,
                short_label,
                cost: bucket_costs[i],
                tokens: bucket_tokens[i],
            }
        })
        .collect();

    let models: Vec<ModelRow> = by_model
        .into_values()
        .map(|m| ModelRow {
            agent: m.agent,
            model: m.model,
            cost: m.priced.then_some(m.cost),
            tokens: m.tokens,
        })
        .collect();

    AggregatedUsage {
        range,
        total_cost,
        total_sessions: total_sessions_set.len(),
        total_tokens,
        cached_input,
        uncached_input,
        cache_write,
        output,
        providers,
        buckets,
        models,
    }
}

fn build_buckets(range: UsageRange, now_ts: i64) -> (Vec<i64>, i64) {
    let dt = Local.timestamp_opt(now_ts, 0).single().unwrap_or_else(Local::now);
    match range {
        UsageRange::Past24h => {
            // 24 one-hour buckets ending at the current local hour.
            let current_hour = dt
                .with_minute(0)
                .and_then(|d| d.with_second(0))
                .and_then(|d| d.with_nanosecond(0))
                .unwrap_or(dt)
                .timestamp();
            let starts = (0..24)
                .map(|i| current_hour - (23 - i) * 3600)
                .collect();
            (starts, 3600)
        }
        UsageRange::Days7 | UsageRange::Days30 | UsageRange::Days90 => {
            let days = range.days();
            let today_start = Local
                .with_ymd_and_hms(dt.year(), dt.month(), dt.day(), 0, 0, 0)
                .earliest()
                .unwrap_or(dt)
                .timestamp();
            let starts = (0..days)
                .map(|i| today_start - (days - 1 - i) * 86400)
                .collect();
            (starts, 86400)
        }
    }
}

fn format_bucket_label(range: UsageRange, ts: i64) -> (String, String) {
    let dt = Local.timestamp_opt(ts, 0).single().unwrap_or_else(Local::now);
    if range.is_hourly() {
        let hour24 = dt.hour();
        let (hour12, suffix) = match hour24 {
            0 => (12, "AM"),
            1..=11 => (hour24, "AM"),
            12 => (12, "PM"),
            _ => (hour24 - 12, "PM"),
        };
        let short = format!("{hour12} {suffix}");
        let full = format!("{}, {hour12}:00 {suffix}", dt.format("%b %-d"));
        (full, short)
    } else {
        let short = dt.format("%b %-d").to_string();
        let full = dt.format("%b %-d, %Y").to_string();
        (full, short)
    }
}

pub fn canonical_agent_id(agent: &str) -> String {
    crate::agl_bridge::agent_base(agent).to_ascii_lowercase()
}

// ---- Formatting Helpers -----------------------------------------------------

pub fn format_usd(amount: f64) -> String {
    if !amount.is_finite() || amount <= 0.0 {
        return "$0.00".into();
    }
    if amount >= 1000.0 {
        // Comma-separated thousands: $1,234.56
        let whole = amount.floor() as u64;
        let cents = ((amount - whole as f64) * 100.0).round() as u64;
        let (whole, cents) = if cents >= 100 { (whole + 1, 0) } else { (whole, cents) };
        format!("${}.{:02}", format_with_commas(whole), cents)
    } else if amount >= 0.01 {
        format!("${amount:.2}")
    } else if amount >= 0.001 {
        format!("${amount:.3}")
    } else {
        "<$0.01".into()
    }
}

fn format_with_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Compact token count matching the dashboard style: 950, 18.4k, 18.4M, 443M, 1.2B.
pub fn format_tokens_compact(n: u64) -> String {
    let fmt = |v: f64, unit: &str| {
        let s = if v < 10.0 {
            format!("{v:.2}")
        } else if v < 100.0 {
            format!("{v:.1}")
        } else {
            format!("{v:.0}")
        };
        let s = s.trim_end_matches('0').trim_end_matches('.');
        format!("{s}{unit}")
    };
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => fmt(n as f64 / 1_000.0, "K"),
        1_000_000..1_000_000_000 => fmt(n as f64 / 1_000_000.0, "M"),
        _ => fmt(n as f64 / 1_000_000_000.0, "B"),
    }
}

pub fn format_pct(pct: f64) -> String {
    if !pct.is_finite() || pct <= 0.0 {
        return "0%".into();
    }
    if pct < 0.1 {
        "<0.1%".into()
    } else if pct >= 99.95 {
        "100%".into()
    } else {
        format!("{pct:.1}%")
    }
}

pub fn format_reset_countdown(resets_at: Option<i64>, now: i64) -> String {
    let Some(ts) = resets_at else {
        return String::new();
    };
    let diff = ts - now;
    if diff <= 60 {
        return "resets now".into();
    }
    let days = diff / 86400;
    let hours = (diff % 86400) / 3600;
    let mins = (diff % 3600) / 60;
    if days > 0 {
        if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("{hours}h {mins}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{mins}m")
    }
}

// ---- Local Collection Entry Point -------------------------------------------

/// Collect local usage events and live quota limits for `enabled_agents`.
/// `fallback_threads` are this device's CodeAny threads (used for agents
/// without native log parsers, or if native logs yielded no events).
/// When `force_limits` is false, recently cached live quota snapshots are
/// reused to avoid tripping strict upstream rate limits.
pub async fn collect_local_snapshot_with_options(
    enabled_agents: Vec<String>,
    fallback_threads: Vec<Thread>,
    force_limits: bool,
) -> DeviceUsageSnapshot {
    let now = Utc::now().timestamp();
    let cutoff = now - MAX_SCAN_AGE_SECS;

    let mut canonical_enabled: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for a in &enabled_agents {
        let base = canonical_agent_id(a);
        if seen.insert(base.clone()) {
            canonical_enabled.push(base);
        }
    }

    let enabled_for_scan = canonical_enabled.clone();
    let (events, codex_fallback_limits) = tokio::task::spawn_blocking(move || {
        scan_local_logs(&enabled_for_scan, &fallback_threads, cutoff)
    })
    .await
    .unwrap_or_default();

    // Fetch live limits concurrently for each enabled agent.
    let mut futs = Vec::new();
    for agent in canonical_enabled {
        let codex_fb = if agent == "codex" {
            codex_fallback_limits.clone()
        } else {
            None
        };
        futs.push(async move { fetch_provider_limits(&agent, codex_fb, force_limits).await });
    }
    let limits = futures::future::join_all(futs).await;

    DeviceUsageSnapshot {
        device_id: None,
        device_name: crate::remote::this_name(),
        events,
        limits,
        collected_at: Utc::now().timestamp(),
    }
}

/// Build a fallback snapshot for a remote device purely from mirrored CodeAny threads
/// (used when a remote device runs an older `codeany serve` without `usage.snapshot`).
pub fn snapshot_from_threads(
    device_id: Option<String>,
    device_name: String,
    threads: &[Thread],
) -> DeviceUsageSnapshot {
    let now = Utc::now().timestamp();
    let cutoff = now - MAX_SCAN_AGE_SECS;
    let events = collect_thread_events(threads, None, cutoff);
    DeviceUsageSnapshot {
        device_id,
        device_name,
        events,
        limits: Vec::new(),
        collected_at: now,
    }
}

/// Load the last persisted usage & limits snapshots from disk so the Usage
/// panel renders immediately on open (stale-while-revalidate).
pub fn load_cached_snapshots() -> Vec<DeviceUsageSnapshot> {
    let path = crate::paths::home().join("usage-snapshot-cache.json");
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Persist the latest usage & limits snapshots to disk for instant next open.
pub fn save_cached_snapshots(snapshots: &[DeviceUsageSnapshot]) {
    let path = crate::paths::home().join("usage-snapshot-cache.json");
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(bytes) = serde_json::to_vec(snapshots) {
        let _ = std::fs::write(path, bytes);
    }
}

// ---- Incremental Per-File Parse Cache ---------------------------------------

#[derive(Clone)]
struct ParsedFileEntry {
    mtime_secs: i64,
    size: u64,
    events: Vec<UsageEvent>,
    codex_rl: Option<(i64, Vec<LimitWindow>)>,
}

fn file_parse_cache() -> &'static Mutex<HashMap<PathBuf, ParsedFileEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, ParsedFileEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn file_stamp(path: &Path) -> Option<(i64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Some((mtime_secs, meta.len()))
}

/// Return cached parsed events for `path` if `(mtime, size)` is unchanged;
/// otherwise invoke `parse` and cache the result in memory.
fn cached_parse_file<F>(
    path: &Path,
    cutoff: i64,
    parse: F,
) -> (Vec<UsageEvent>, Option<(i64, Vec<LimitWindow>)>)
where
    F: FnOnce(&Path) -> (Vec<UsageEvent>, Option<(i64, Vec<LimitWindow>)>),
{
    let Some((mtime_secs, size)) = file_stamp(path) else {
        return (Vec::new(), None);
    };
    if let Ok(guard) = file_parse_cache().lock()
        && let Some(entry) = guard.get(path)
        && entry.mtime_secs == mtime_secs
        && entry.size == size
    {
        let events = entry
            .events
            .iter()
            .filter(|e| e.timestamp >= cutoff)
            .cloned()
            .collect();
        return (events, entry.codex_rl.clone());
    }
    let (all_events, codex_rl) = parse(path);
    if let Ok(mut guard) = file_parse_cache().lock() {
        // Keep cache bounded if a machine accumulates huge numbers of files.
        if guard.len() > 8_000 {
            guard.clear();
        }
        guard.insert(
            path.to_path_buf(),
            ParsedFileEntry {
                mtime_secs,
                size,
                events: all_events.clone(),
                codex_rl: codex_rl.clone(),
            },
        );
    }
    let filtered = all_events
        .into_iter()
        .filter(|e| e.timestamp >= cutoff)
        .collect();
    (filtered, codex_rl)
}

// ---- Native Log Scanners ----------------------------------------------------

fn scan_local_logs(
    enabled_agents: &[String],
    fallback_threads: &[Thread],
    cutoff: i64,
) -> (Vec<UsageEvent>, Option<Vec<LimitWindow>>) {
    let user_home = crate::paths::user_home();
    let agl_agents = agl::config::home().join("agents");
    let mut events = Vec::new();
    let mut native_agents_with_data: HashSet<String> = HashSet::new();
    let mut codex_fallback_limits: Option<Vec<LimitWindow>> = None;

    let want = |id: &str| enabled_agents.is_empty() || enabled_agents.iter().any(|a| a == id);

    if want("codex") {
        let (codex_events, rl) = scan_codex(&user_home, &agl_agents, cutoff);
        if !codex_events.is_empty() {
            native_agents_with_data.insert("codex".into());
            events.extend(codex_events);
        }
        codex_fallback_limits = rl;
    }

    if want("claude") {
        let claude_events = scan_claude(&user_home, &agl_agents, cutoff);
        if !claude_events.is_empty() {
            native_agents_with_data.insert("claude".into());
            events.extend(claude_events);
        }
    }

    if want("antigravity") {
        let agy_events = scan_antigravity(&user_home, &agl_agents, cutoff);
        if !agy_events.is_empty() {
            native_agents_with_data.insert("antigravity".into());
            events.extend(agy_events);
        }
    }

    if want("gemini") {
        let gemini_events = scan_gemini(&user_home, cutoff);
        if !gemini_events.is_empty() {
            native_agents_with_data.insert("gemini".into());
            events.extend(gemini_events);
        }
    }

    if want("opencode") {
        let oc_events = scan_opencode(&user_home, &agl_agents, cutoff);
        if !oc_events.is_empty() {
            native_agents_with_data.insert("opencode".into());
            events.extend(oc_events);
        }
    }

    if want("pi") {
        let pi_events = scan_pi(&user_home, &agl_agents, cutoff);
        if !pi_events.is_empty() {
            native_agents_with_data.insert("pi".into());
            events.extend(pi_events);
        }
    }

    if want("grok") {
        let grok_events = scan_grok(&user_home, &agl_agents, cutoff);
        if !grok_events.is_empty() {
            native_agents_with_data.insert("grok".into());
            events.extend(grok_events);
        }
    }

    // Fallback to CodeAny's own recorded TurnUsage for any enabled agent that
    // didn't yield native log events (custom agents, Cursor, Kimi, etc., or if
    // native logs were cleared).
    let thread_events = collect_thread_events(fallback_threads, Some(&native_agents_with_data), cutoff);
    events.extend(thread_events);

    (events, codex_fallback_limits)
}

fn collect_thread_events(
    threads: &[Thread],
    skip_agents: Option<&HashSet<String>>,
    cutoff: i64,
) -> Vec<UsageEvent> {
    let mut events = Vec::new();
    for thread in threads {
        let mut current_agent = canonical_agent_id(&thread.agent);
        let mut current_model = thread.model.clone().unwrap_or_else(|| "unknown".into());
        // Walk items; Handoff updates the active agent/model for subsequent turns.
        for item in &thread.items {
            match item {
                ChatItem::Handoff { to_agent, .. } => {
                    current_agent = canonical_agent_id(to_agent);
                }
                ChatItem::TurnEnd { at, usage: Some(u), .. } => {
                    let ts = at.map(|s| s as i64).unwrap_or(thread.updated_at as i64);
                    if ts < cutoff {
                        continue;
                    }
                    if skip_agents.is_some_and(|skip| skip.contains(&current_agent)) {
                        continue;
                    }
                    if current_model.is_empty() {
                        current_model = "unknown".into();
                    }
                    let ev = UsageEvent {
                        timestamp: ts,
                        agent: current_agent.clone(),
                        model: current_model.clone(),
                        session_id: format!("thread-{}", thread.id),
                        uncached_input: u.input,
                        cache_read: u.cache_read,
                        cache_write: u.cache_write.unwrap_or(0),
                        output: u.output,
                    };
                    if ev.total_tokens() > 0 {
                        events.push(ev);
                    }
                }
                _ => {}
            }
        }
    }
    events
}

fn file_modified_since(path: &Path, cutoff_ts: i64) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let Ok(mtime) = meta.modified() else {
        return true;
    };
    let ts = mtime
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    ts >= cutoff_ts
}

fn collect_files_recursive(dir: &Path, ext: &str, cutoff: i64, out: &mut Vec<PathBuf>, max_depth: usize) {
    if max_depth == 0 || !dir.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            collect_files_recursive(&path, ext, cutoff, out, max_depth - 1);
        } else if ft.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some(ext)
            && file_modified_since(&path, cutoff)
        {
            out.push(path);
        }
    }
}

fn parse_iso_timestamp(val: Option<&Value>) -> Option<i64> {
    let val = val?;
    if let Some(s) = val.as_str() {
        let s = s.trim();
        if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
            return Some(dt.timestamp());
        }
        if let Ok(n) = s.parse::<i64>() {
            return Some(if n > 10_000_000_000 { n / 1000 } else { n });
        }
    } else if let Some(n) = val.as_i64() {
        // Handle milliseconds vs seconds
        return Some(if n > 10_000_000_000 { n / 1000 } else { n });
    } else if let Some(n) = val.as_f64()
        && n.is_finite()
        && n > 0.0
    {
        let n = n as i64;
        return Some(if n > 10_000_000_000 { n / 1000 } else { n });
    }
    None
}

// ---- Codex Scanner ----------------------------------------------------------

fn scan_codex(
    user_home: &Path,
    agl_agents: &Path,
    cutoff: i64,
) -> (Vec<UsageEvent>, Option<Vec<LimitWindow>>) {
    let mut roots = Vec::new();
    if let Some(custom) = crate::agl_bridge::original_agent_env("CODEX_HOME") {
        roots.push(PathBuf::from(custom));
    }
    roots.push(user_home.join(".codex"));
    roots.push(agl_agents.join("codex"));

    let mut files = Vec::new();
    let mut seen_paths = HashSet::new();
    for root in roots {
        for sub in ["sessions", "archived_sessions"] {
            let dir = root.join(sub);
            let mut found = Vec::new();
            collect_files_recursive(&dir, "jsonl", cutoff, &mut found, 6);
            for p in found {
                let canon = std::fs::canonicalize(&p).unwrap_or(p);
                if seen_paths.insert(canon.clone()) {
                    files.push(canon);
                }
            }
        }
    }

    let mut events = Vec::new();
    let mut latest_rl: Option<(i64, Vec<LimitWindow>)> = None;

    for path in files {
        let (file_events, file_rl) = cached_parse_file(&path, cutoff, |p| {
            let mut evs = Vec::new();
            let mut rl = None;
            parse_codex_file(p, 0, &mut evs, &mut rl);
            (evs, rl)
        });
        events.extend(file_events);
        if let Some((ts, windows)) = file_rl
            && latest_rl.as_ref().is_none_or(|(prev_ts, _)| ts >= *prev_ts)
        {
            latest_rl = Some((ts, windows));
        }
    }

    (events, latest_rl.map(|(_, w)| w))
}

fn parse_codex_file(
    path: &Path,
    cutoff: i64,
    out: &mut Vec<UsageEvent>,
    latest_rl: &mut Option<(i64, Vec<LimitWindow>)>,
) {
    let Ok(file) = File::open(path) else { return };
    let reader = BufReader::new(file);
    let mut session_id = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut model = String::from("gpt-5");
    // Track previous cumulative totals so duplicate `token_count` frames never double-count.
    let mut prev_total: Option<(u64, u64, u64)> = None;

    for line in reader.lines().map_while(Result::ok) {
        if !line.contains("token_count")
            && !line.contains("turn_context")
            && !line.contains("session_meta")
        {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let kind = v["type"].as_str().unwrap_or("");
        match kind {
            "session_meta" => {
                if let Some(id) = v["payload"]["id"].as_str() {
                    session_id = id.to_string();
                }
                if let Some(m) = v["payload"]["model"].as_str() {
                    model = m.to_string();
                }
            }
            "turn_context" => {
                if let Some(m) = v["payload"]["model"].as_str()
                    && !m.is_empty()
                {
                    model = m.to_string();
                }
            }
            "event_msg" => {
                let payload = &v["payload"];
                if payload["type"].as_str() != Some("token_count") {
                    continue;
                }
                let ts = parse_iso_timestamp(v.get("timestamp")).unwrap_or(0);

                // Extract rate limits (always consider latest across all files).
                if let Some(rl) = payload.get("rate_limits").filter(|r| r.is_object()) {
                    let windows = parse_codex_rollout_rate_limits(rl);
                    if !windows.is_empty()
                        && latest_rl.as_ref().is_none_or(|(prev_ts, _)| ts >= *prev_ts)
                    {
                        *latest_rl = Some((ts, windows));
                    }
                }

                let info = &payload["info"];
                if !info.is_object() {
                    continue;
                }
                let (input_raw, cached, output) = if let Some(tot) = info.get("total_token_usage").filter(|t| t.is_object()) {
                    let cur = (
                        tot["input_tokens"].as_u64().unwrap_or(0),
                        tot["cached_input_tokens"].as_u64().unwrap_or(0),
                        tot["output_tokens"].as_u64().unwrap_or(0),
                    );
                    let delta = match prev_total {
                        Some(p) if cur.0 >= p.0 && cur.1 >= p.1 && cur.2 >= p.2 => {
                            (cur.0 - p.0, cur.1 - p.1, cur.2 - p.2)
                        }
                        Some(p) if cur == p => (0, 0, 0),
                        _ => cur,
                    };
                    prev_total = Some(cur);
                    delta
                } else if let Some(last) = info.get("last_token_usage").filter(|t| t.is_object()) {
                    (
                        last["input_tokens"].as_u64().unwrap_or(0),
                        last["cached_input_tokens"].as_u64().unwrap_or(0),
                        last["output_tokens"].as_u64().unwrap_or(0),
                    )
                } else {
                    continue;
                };

                if ts < cutoff || (input_raw == 0 && output == 0) {
                    continue;
                }
                let cache_read = cached.min(input_raw);
                let uncached_input = input_raw.saturating_sub(cache_read);
                out.push(UsageEvent {
                    timestamp: ts,
                    agent: "codex".into(),
                    model: model.clone(),
                    session_id: session_id.clone(),
                    uncached_input,
                    cache_read,
                    cache_write: 0,
                    output,
                });
            }
            _ => {}
        }
    }
}

fn parse_codex_rollout_rate_limits(rl: &Value) -> Vec<LimitWindow> {
    let mut out = Vec::new();
    for (key, default_label, default_secs) in [
        ("primary", "Session", 5 * 3600u64),
        ("secondary", "Weekly", 7 * 86400u64),
    ] {
        let Some(w) = rl.get(key).filter(|w| w.is_object()) else {
            continue;
        };
        let Some(used) = w["used_percent"].as_f64() else {
            continue;
        };
        let used_pct = used.clamp(0.0, 100.0);
        let window_secs = w["window_minutes"]
            .as_u64()
            .map(|m| m * 60)
            .or(Some(default_secs));
        let label = match window_secs {
            Some(s) if s >= 6 * 86400 => "Weekly".to_string(),
            Some(s) if s <= 12 * 3600 => "Session".to_string(),
            _ => default_label.to_string(),
        };
        let resets_at = w["resets_at"].as_i64();
        let extra = if key == "secondary" {
            rl.get("credits").and_then(format_credit_balance)
        } else {
            None
        };
        out.push(LimitWindow {
            label,
            remaining_pct: (100.0 - used_pct).clamp(0.0, 100.0),
            used_pct,
            resets_at,
            window_secs,
            extra,
        });
    }
    out
}

// ---- Claude Code Scanner ----------------------------------------------------

fn scan_claude(user_home: &Path, agl_agents: &Path, cutoff: i64) -> Vec<UsageEvent> {
    let mut roots = Vec::new();
    if let Some(custom) = crate::agl_bridge::original_agent_env("CLAUDE_CONFIG_DIR") {
        roots.push(PathBuf::from(custom).join("projects"));
    }
    roots.push(user_home.join(".claude").join("projects"));
    roots.push(user_home.join(".config").join("claude").join("projects"));
    roots.push(agl_agents.join("claude").join("projects"));

    let mut files = Vec::new();
    let mut seen_paths = HashSet::new();
    for dir in roots {
        let mut found = Vec::new();
        collect_files_recursive(&dir, "jsonl", cutoff, &mut found, 5);
        for p in found {
            let canon = std::fs::canonicalize(&p).unwrap_or(p);
            if seen_paths.insert(canon.clone()) {
                files.push(canon);
            }
        }
    }

    let mut events = Vec::new();
    for path in files {
        let (file_events, _) = cached_parse_file(&path, cutoff, |p| {
            let mut deduped = HashMap::new();
            let mut undeduped = Vec::new();
            parse_claude_file(p, 0, &mut deduped, &mut undeduped);
            undeduped.extend(deduped.into_values());
            (undeduped, None)
        });
        events.extend(file_events);
    }
    events
}

fn parse_claude_file(
    path: &Path,
    cutoff: i64,
    deduped: &mut HashMap<String, UsageEvent>,
    undeduped: &mut Vec<UsageEvent>,
) {
    let Ok(file) = File::open(path) else { return };
    let reader = BufReader::new(file);
    let fallback_session = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    for line in reader.lines().map_while(Result::ok) {
        if !line.contains("\"usage\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v["type"].as_str() != Some("assistant") {
            continue;
        }
        let msg = &v["message"];
        let usage = &msg["usage"];
        if !usage.is_object() {
            continue;
        }
        let Some(ts) = parse_iso_timestamp(v.get("timestamp")) else {
            continue;
        };
        if ts < cutoff {
            continue;
        }
        let model = msg["model"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.starts_with('<'))
            .unwrap_or("claude-sonnet-4-6")
            .to_string();
        let uncached_input = usage["input_tokens"].as_u64().unwrap_or(0);
        let cache_read = usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
        let cache_write = usage["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        let output = usage["output_tokens"].as_u64().unwrap_or(0);
        if uncached_input + cache_read + cache_write + output == 0 {
            continue;
        }
        let session_id = v["sessionId"]
            .as_str()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| fallback_session.clone());

        let ev = UsageEvent {
            timestamp: ts,
            agent: "claude".into(),
            model,
            session_id,
            uncached_input,
            cache_read,
            cache_write,
            output,
        };

        let msg_id = msg["id"].as_str().unwrap_or("");
        let req_id = v["requestId"].as_str().unwrap_or("");
        if !msg_id.is_empty() || !req_id.is_empty() {
            let key = format!("{msg_id}:{req_id}");
            deduped
                .entry(key)
                .and_modify(|existing| {
                    if ev.output >= existing.output || ev.total_tokens() > existing.total_tokens() {
                        *existing = ev.clone();
                    }
                })
                .or_insert(ev);
        } else {
            undeduped.push(ev);
        }
    }
}

// ---- Antigravity Scanner ----------------------------------------------------

fn scan_antigravity(user_home: &Path, agl_agents: &Path, cutoff: i64) -> Vec<UsageEvent> {
    let brains = [
        user_home.join(".gemini").join("antigravity-cli").join("brain"),
        user_home.join(".gemini").join("antigravity").join("brain"),
        agl_agents.join("antigravity").join("brain"),
    ];

    let mut seen_conv = HashSet::new();
    let mut events = Vec::new();

    for brain_dir in brains {
        let Ok(entries) = std::fs::read_dir(&brain_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let conv_dir = entry.path();
            if !conv_dir.is_dir() {
                continue;
            }
            let transcript = conv_dir
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if !transcript.is_file() || !file_modified_since(&transcript, cutoff) {
                continue;
            }
            let canon = std::fs::canonicalize(&transcript).unwrap_or(transcript);
            if !seen_conv.insert(canon.clone()) {
                continue;
            }
            let session_id = conv_dir
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let (file_events, _) = cached_parse_file(&canon, cutoff, |p| {
                let mut evs = Vec::new();
                parse_antigravity_transcript(p, &session_id, 0, &mut evs);
                (evs, None)
            });
            events.extend(file_events);
        }
    }

    events
}

fn parse_antigravity_transcript(
    path: &Path,
    session_id: &str,
    cutoff: i64,
    out: &mut Vec<UsageEvent>,
) {
    let Ok(file) = File::open(path) else { return };
    let reader = BufReader::new(file);

    for line in reader.lines().map_while(Result::ok) {
        if !line.contains("\"input_tokens\"") && !line.contains("\"output_tokens\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(ts) = parse_iso_timestamp(v.get("created_at").or_else(|| v.get("timestamp"))) else {
            continue;
        };
        if ts < cutoff {
            continue;
        }
        let uncached_input = v["input_tokens"].as_u64().unwrap_or(0);
        let cache_read = v["cache_read_tokens"].as_u64().unwrap_or(0);
        let cache_write = v["cache_write_tokens"].as_u64().unwrap_or(0);
        let output = v["output_tokens"].as_u64().unwrap_or(0);
        if uncached_input + cache_read + cache_write + output == 0 {
            continue;
        }
        let model = v["model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("antigravity")
            .to_string();

        out.push(UsageEvent {
            timestamp: ts,
            agent: "antigravity".into(),
            model,
            session_id: session_id.to_string(),
            uncached_input,
            cache_read,
            cache_write,
            output,
        });
    }
}

// ---- Gemini CLI Scanner -----------------------------------------------------

fn scan_gemini(user_home: &Path, cutoff: i64) -> Vec<UsageEvent> {
    let tmp_dir = user_home.join(".gemini").join("tmp");
    let mut files = Vec::new();
    collect_files_recursive(&tmp_dir, "json", cutoff, &mut files, 4);

    let mut events = Vec::new();
    for path in files {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        if !name.starts_with("session-") {
            continue;
        }
        let canon = std::fs::canonicalize(&path).unwrap_or(path);
        let (file_events, _) = cached_parse_file(&canon, cutoff, |p| {
            let mut evs = Vec::new();
            let Ok(bytes) = std::fs::read(p) else { return (evs, None) };
            let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return (evs, None) };
            let session_id = v["sessionId"]
                .as_str()
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| name.clone());
            let Some(messages) = v["messages"].as_array() else { return (evs, None) };
            for msg in messages {
                if msg["type"].as_str() != Some("gemini") {
                    continue;
                }
                let Some(tokens) = msg.get("tokens").filter(|t| t.is_object()) else {
                    continue;
                };
                let Some(ts) = parse_iso_timestamp(msg.get("timestamp")) else {
                    continue;
                };
                let input_raw = tokens["input"].as_u64().unwrap_or(0);
                let cached = tokens["cached"].as_u64().unwrap_or(0).min(input_raw);
                let output = tokens["output"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_add(tokens["thoughts"].as_u64().unwrap_or(0));
                if input_raw + output == 0 {
                    continue;
                }
                let model = msg["model"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("gemini-2.5-pro")
                    .to_string();
                evs.push(UsageEvent {
                    timestamp: ts,
                    agent: "gemini".into(),
                    model,
                    session_id: session_id.clone(),
                    uncached_input: input_raw.saturating_sub(cached),
                    cache_read: cached,
                    cache_write: 0,
                    output,
                });
            }
            (evs, None)
        });
        events.extend(file_events);
    }
    events
}

// ---- OpenCode Scanner -------------------------------------------------------

fn scan_opencode(user_home: &Path, agl_agents: &Path, cutoff: i64) -> Vec<UsageEvent> {
    let db_paths = [
        user_home.join(".local/share/opencode/opencode.db"),
        agl_agents.join("opencode/opencode.db"),
    ];
    let mut events = Vec::new();
    let mut seen_ids = HashSet::new();

    for db_path in db_paths {
        if !db_path.is_file() {
            continue;
        }
        let Ok(conn) = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            continue;
        };
        let Ok(mut stmt) = conn.prepare("SELECT id, session_id, data FROM message") else {
            continue;
        };
        let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        }) else {
            continue;
        };
        for row in rows.flatten() {
            let (id, session_id, data_str) = row;
            if !seen_ids.insert(id) {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&data_str) else {
                continue;
            };
            if v["role"].as_str() != Some("assistant") {
                continue;
            }
            let Some(tokens) = v.get("tokens").filter(|t| t.is_object()) else {
                continue;
            };
            let Some(ts) = parse_iso_timestamp(v["time"].get("created")) else {
                continue;
            };
            if ts < cutoff {
                continue;
            }
            let uncached_input = tokens["input"].as_u64().unwrap_or(0);
            let output = tokens["output"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(tokens["reasoning"].as_u64().unwrap_or(0));
            let cache_read = tokens["cache"]["read"].as_u64().unwrap_or(0);
            let cache_write = tokens["cache"]["write"].as_u64().unwrap_or(0);
            if uncached_input + cache_read + cache_write + output == 0 {
                continue;
            }
            let model = v["modelID"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_string();
            events.push(UsageEvent {
                timestamp: ts,
                agent: "opencode".into(),
                model,
                session_id,
                uncached_input,
                cache_read,
                cache_write,
                output,
            });
        }
    }

    events
}

// ---- Pi Scanner -------------------------------------------------------------

fn scan_pi(user_home: &Path, agl_agents: &Path, cutoff: i64) -> Vec<UsageEvent> {
    let dirs = [
        user_home.join(".pi/agent/sessions"),
        agl_agents.join("pi"),
    ];
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for dir in dirs {
        let mut found = Vec::new();
        collect_files_recursive(&dir, "jsonl", cutoff, &mut found, 5);
        for p in found {
            let canon = std::fs::canonicalize(&p).unwrap_or(p);
            if seen.insert(canon.clone()) {
                files.push(canon);
            }
        }
    }
    let mut events = Vec::new();
    for path in files {
        let (file_events, _) = cached_parse_file(&path, cutoff, |p| {
            let mut evs = Vec::new();
            let Ok(file) = File::open(p) else { return (evs, None) };
            let session_id = p
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                if !line.contains("\"usage\"") {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                let msg = &v["message"];
                if msg["role"].as_str() != Some("assistant") {
                    continue;
                }
                let Some(u) = msg.get("usage").filter(|u| u.is_object()) else { continue };
                let Some(ts) = parse_iso_timestamp(v.get("timestamp").or_else(|| msg.get("timestamp"))) else {
                    continue;
                };
                let uncached_input = u["input"].as_u64().unwrap_or(0);
                let output = u["output"].as_u64().unwrap_or(0);
                let cache_read = u["cacheRead"].as_u64().unwrap_or(0);
                let cache_write = u["cacheWrite"].as_u64().unwrap_or(0);
                if uncached_input + cache_read + cache_write + output == 0 {
                    continue;
                }
                let model = msg["model"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown")
                    .to_string();
                evs.push(UsageEvent {
                    timestamp: ts,
                    agent: "pi".into(),
                    model,
                    session_id: session_id.clone(),
                    uncached_input,
                    cache_read,
                    cache_write,
                    output,
                });
            }
            (evs, None)
        });
        events.extend(file_events);
    }
    events
}

// ---- Grok Build Scanner -----------------------------------------------------

fn grok_homes(user_home: &Path, agl_agents: &Path) -> Vec<PathBuf> {
    let mut homes = Vec::new();
    if let Ok(custom) = std::env::var("GROK_HOME")
        && !custom.trim().is_empty()
    {
        homes.push(PathBuf::from(custom));
    }
    homes.push(user_home.join(".grok"));
    homes.push(agl_agents.join("grok"));
    homes
}

fn scan_grok(user_home: &Path, agl_agents: &Path, cutoff: i64) -> Vec<UsageEvent> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for home in grok_homes(user_home, agl_agents) {
        let sessions_dir = home.join("sessions");
        let Ok(project_dirs) = std::fs::read_dir(&sessions_dir) else {
            continue;
        };
        for proj in project_dirs.flatten() {
            let proj_path = proj.path();
            if !proj_path.is_dir() {
                continue;
            }
            let Ok(session_dirs) = std::fs::read_dir(&proj_path) else {
                continue;
            };
            for sess in session_dirs.flatten() {
                let usage_path = sess.path().join("usage.json");
                if !usage_path.is_file() || !file_modified_since(&usage_path, cutoff) {
                    continue;
                }
                let canon = std::fs::canonicalize(&usage_path).unwrap_or(usage_path);
                if seen.insert(canon.clone()) {
                    files.push(canon);
                }
            }
        }
    }

    let mut events = Vec::new();
    for path in files {
        let (file_events, _) = cached_parse_file(&path, cutoff, |p| {
            let mut evs = Vec::new();
            parse_grok_usage_file(p, 0, &mut evs);
            (evs, None)
        });
        events.extend(file_events);
    }
    events
}

fn parse_grok_usage_file(path: &Path, cutoff: i64, out: &mut Vec<UsageEvent>) {
    let Ok(bytes) = std::fs::read(path) else { return };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return };
    let session_id = v["sessionId"]
        .as_str()
        .map(ToOwned::to_owned)
        .or_else(|| {
            path.parent()
                .and_then(|p| p.file_name())
                .map(|s| s.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    let fallback_ts = parse_iso_timestamp(v.get("updatedAt")).unwrap_or(0);

    let push_model_map = |map: &serde_json::Map<String, Value>,
                          ts: i64,
                          session_id: &str,
                          out: &mut Vec<UsageEvent>| {
        if ts < cutoff {
            return;
        }
        for (model, u) in map {
            let input_raw = u["inputTokens"].as_u64().unwrap_or(0);
            let cached = u["cachedReadTokens"].as_u64().unwrap_or(0).min(input_raw);
            let cache_write = u["cacheCreationTokens"].as_u64().unwrap_or(0);
            let output = u["outputTokens"].as_u64().unwrap_or(0);
            if input_raw + cache_write + output == 0 {
                continue;
            }
            out.push(UsageEvent {
                timestamp: ts,
                agent: "grok".into(),
                model: model.clone(),
                session_id: session_id.to_string(),
                uncached_input: input_raw.saturating_sub(cached),
                cache_read: cached,
                cache_write,
                output,
            });
        }
    };

    if let Some(turns) = v["turns"].as_array().filter(|t| !t.is_empty()) {
        for turn in turns {
            let ts = parse_iso_timestamp(turn.get("endedAt")).unwrap_or(fallback_ts);
            if let Some(mu) = turn["modelUsage"].as_object() {
                push_model_map(mu, ts, &session_id, out);
            } else {
                let input_raw = turn["inputTokens"].as_u64().unwrap_or(0);
                let cached = turn["cachedReadTokens"].as_u64().unwrap_or(0).min(input_raw);
                let cache_write = turn["cacheCreationTokens"].as_u64().unwrap_or(0);
                let output = turn["outputTokens"].as_u64().unwrap_or(0);
                if ts >= cutoff && input_raw + cache_write + output > 0 {
                    out.push(UsageEvent {
                        timestamp: ts,
                        agent: "grok".into(),
                        model: turn["primaryModelId"]
                            .as_str()
                            .unwrap_or("grok")
                            .to_string(),
                        session_id: session_id.clone(),
                        uncached_input: input_raw.saturating_sub(cached),
                        cache_read: cached,
                        cache_write,
                        output,
                    });
                }
            }
        }
    } else if let Some(mu) = v["session"]["modelUsage"].as_object() {
        push_model_map(mu, fallback_ts, &session_id, out);
    }
}

// ---- Live Limits Cache & Fetchers -------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct CachedProviderLimits {
    fetched_at: i64,
    #[serde(default)]
    retry_after: Option<i64>,
    limits: Option<ProviderLimits>,
}

fn limits_cache_path() -> PathBuf {
    crate::paths::home().join("usage-limits-cache.json")
}

fn load_limits_cache() -> HashMap<String, CachedProviderLimits> {
    std::fs::read(limits_cache_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_limits_cache(cache: &HashMap<String, CachedProviderLimits>) {
    let path = limits_cache_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(bytes) = serde_json::to_vec(cache) {
        let _ = std::fs::write(path, bytes);
    }
}

fn limits_cache_mem() -> &'static Mutex<HashMap<String, CachedProviderLimits>> {
    static MEM: OnceLock<Mutex<HashMap<String, CachedProviderLimits>>> = OnceLock::new();
    MEM.get_or_init(|| Mutex::new(load_limits_cache()))
}

fn cached_limits_for(agent: &str) -> Option<CachedProviderLimits> {
    limits_cache_mem().lock().ok()?.get(agent).cloned()
}

fn store_cached_limits(agent: &str, entry: CachedProviderLimits) {
    if let Ok(mut guard) = limits_cache_mem().lock() {
        guard.insert(agent.to_string(), entry);
        save_limits_cache(&guard);
    }
}

fn provider_limits_ttl(agent: &str) -> i64 {
    match agent {
        "claude" => 180,
        "antigravity" => 180,
        "gemini" => 180,
        "codex" => 120,
        "grok" => 90,
        _ => 120,
    }
}

async fn fetch_provider_limits(
    agent: &str,
    codex_fallback: Option<Vec<LimitWindow>>,
    force: bool,
) -> ProviderLimits {
    if !matches!(agent, "codex" | "claude" | "antigravity" | "gemini" | "grok") {
        return ProviderLimits {
            agent: agent.to_string(),
            windows: Vec::new(),
            status: LimitStatus::Unsupported,
        };
    }

    let now = Utc::now().timestamp();
    let ttl = provider_limits_ttl(agent);
    let cached = cached_limits_for(agent);

    // Reuse cached limits when within TTL (on passive opens) or while inside a 429 cooldown.
    if let Some(ref c) = cached {
        let within_retry_after = c.retry_after.is_some_and(|until| now < until);
        let fresh_ok = !force && c.limits.is_some() && (now - c.fetched_at) < ttl;
        if fresh_ok || within_retry_after {
            if let Some(limits) = c.limits.clone() {
                return limits;
            }
            if within_retry_after {
                return ProviderLimits {
                    agent: agent.to_string(),
                    windows: Vec::new(),
                    status: LimitStatus::Unavailable(
                        "Quota API is temporarily rate-limited — try again shortly".into(),
                    ),
                };
            }
        }
    }

    let fetched = match agent {
        "codex" => fetch_codex_limits(codex_fallback).await,
        "claude" => fetch_claude_limits(cached.as_ref()).await,
        "antigravity" => fetch_antigravity_limits().await,
        "gemini" => fetch_gemini_limits().await,
        "grok" => fetch_grok_limits().await,
        _ => unreachable!(),
    };

    // Persist successful results; on transient errors preserve last known good limits.
    if matches!(fetched.status, LimitStatus::Ok) && !fetched.windows.is_empty() {
        store_cached_limits(
            agent,
            CachedProviderLimits {
                fetched_at: now,
                retry_after: None,
                limits: Some(fetched.clone()),
            },
        );
        return fetched;
    }

    if let Some(prev_ok) = cached.and_then(|c| c.limits) {
        return prev_ok;
    }
    fetched
}

fn find_grok_binary() -> Option<PathBuf> {
    let cfg = agl::config::Config::load().unwrap_or_default();
    if let Some(def) = agl::agents::find_def(&cfg, "grok")
        && let Some(bin) = agl::agents::find_binary(&def)
    {
        return Some(bin);
    }
    let home = crate::paths::user_home();
    for rel in [".local/bin/grok", ".grok/bin/grok"] {
        let p = home.join(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    agl::shellenv::which("grok")
}

async fn fetch_grok_limits() -> ProviderLimits {
    // 1. Try `grok usage --json` first when supported by the installed CLI / leader.
    if let Ok(windows) = fetch_grok_limits_cli().await
        && !windows.is_empty()
    {
        return ProviderLimits {
            agent: "grok".into(),
            windows,
            status: LimitStatus::Ok,
        };
    }

    // 2. Fall back to the latest billing credits config recorded in `~/.grok/logs/unified.jsonl`.
    let user_home = crate::paths::user_home();
    let agl_agents = agl::config::home().join("agents");
    let log_windows = tokio::task::spawn_blocking(move || read_grok_limits_from_logs(&user_home, &agl_agents))
        .await
        .ok()
        .flatten();
    if let Some(windows) = log_windows
        && !windows.is_empty()
    {
        return ProviderLimits {
            agent: "grok".into(),
            windows,
            status: LimitStatus::Ok,
        };
    }

    ProviderLimits {
        agent: "grok".into(),
        windows: Vec::new(),
        status: LimitStatus::Unavailable("Run Grok once or open /usage in Grok to sync quota".into()),
    }
}

async fn fetch_grok_limits_cli() -> Result<Vec<LimitWindow>, String> {
    let bin = find_grok_binary().ok_or_else(|| "grok CLI not found".to_string())?;
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(["usage", "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = tokio::time::timeout(Duration::from_secs(6), cmd.output())
        .await
        .map_err(|_| "Timed out running grok usage".to_string())?
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err("grok usage exited non-zero".into());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let body: Value = serde_json::from_str(stdout.trim()).map_err(|e| e.to_string())?;
    Ok(parse_grok_billing_config(&body))
}

fn read_grok_limits_from_logs(user_home: &Path, agl_agents: &Path) -> Option<Vec<LimitWindow>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    const MAX_TAIL_BYTES: u64 = 4 * 1024 * 1024;

    let mut best: Option<(i64, Vec<LimitWindow>)> = None;
    for home in grok_homes(user_home, agl_agents) {
        let log_path = home.join("logs").join("unified.jsonl");
        let Ok(mut file) = File::open(&log_path) else {
            continue;
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len > MAX_TAIL_BYTES {
            let _ = file.seek(SeekFrom::Start(len - MAX_TAIL_BYTES));
        }
        let mut buf = String::new();
        if file.read_to_string(&mut buf).is_err() {
            continue;
        }
        for line in buf.lines().rev() {
            if !line.contains("billing: fetched credits config") {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let ts = parse_iso_timestamp(v.get("ts")).unwrap_or(0);
            let cfg = &v["ctx"]["config"];
            let windows = parse_grok_billing_config(cfg);
            if !windows.is_empty() && best.as_ref().is_none_or(|(prev_ts, _)| ts >= *prev_ts) {
                best = Some((ts, windows));
            }
            break;
        }
    }
    best.map(|(_, w)| w)
}

fn parse_grok_billing_config(cfg: &Value) -> Vec<LimitWindow> {
    let mut windows = Vec::new();
    let used = cfg["creditUsagePercent"]
        .as_f64()
        .or_else(|| cfg["usedPercent"].as_f64())
        .or_else(|| cfg["used_percent"].as_f64());
    let Some(used_pct) = used.map(|u| u.clamp(0.0, 100.0)) else {
        return windows;
    };
    let period = &cfg["currentPeriod"];
    let period_type = period["type"].as_str().unwrap_or("");
    let (label, default_secs) = match period_type {
        "USAGE_PERIOD_TYPE_WEEKLY" => ("Weekly", Some(7 * 86400u64)),
        "USAGE_PERIOD_TYPE_MONTHLY" => ("Monthly", Some(30 * 86400u64)),
        "USAGE_PERIOD_TYPE_DAILY" => ("Daily", Some(86400u64)),
        _ => ("Weekly", Some(7 * 86400u64)),
    };
    let start_ts = parse_iso_timestamp(period.get("start").or_else(|| cfg.get("billingPeriodStart")));
    let end_ts = parse_iso_timestamp(period.get("end").or_else(|| cfg.get("billingPeriodEnd")))
        .filter(|&ts| ts > 0);
    let window_secs = start_ts
        .zip(end_ts)
        .and_then(|(s, e)| (e > s).then_some((e - s) as u64))
        .or(default_secs);
    let extra = cfg["prepaidBalance"]["val"]
        .as_f64()
        .filter(|&v| v > 0.0)
        .map(|v| format_usd(v));
    windows.push(LimitWindow {
        label: label.to_string(),
        remaining_pct: (100.0 - used_pct).clamp(0.0, 100.0),
        used_pct,
        resets_at: end_ts,
        window_secs,
        extra,
    });
    windows
}

fn find_antigravity_binary() -> Option<PathBuf> {
    let cfg = agl::config::Config::load().unwrap_or_default();
    if let Some(def) = agl::agents::find_def(&cfg, "antigravity")
        && let Some(bin) = agl::agents::find_binary(&def)
    {
        return Some(bin);
    }
    let home = crate::paths::user_home();
    for rel in [
        ".local/bin/agy",
        ".gemini/antigravity-cli/bin/agy",
        ".gemini/antigravity/bin/agy",
        ".antigravity/bin/agy",
    ] {
        let p = home.join(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    agl::shellenv::which("agy")
}

async fn fetch_antigravity_limits() -> ProviderLimits {
    match fetch_antigravity_limits_cli().await {
        Ok(windows) if !windows.is_empty() => ProviderLimits {
            agent: "antigravity".into(),
            windows,
            status: LimitStatus::Ok,
        },
        Ok(_) => ProviderLimits {
            agent: "antigravity".into(),
            windows: Vec::new(),
            status: LimitStatus::Unavailable("No active Antigravity quota buckets".into()),
        },
        Err(err) => ProviderLimits {
            agent: "antigravity".into(),
            windows: Vec::new(),
            status: LimitStatus::Unavailable(err),
        },
    }
}

async fn fetch_antigravity_limits_cli() -> Result<Vec<LimitWindow>, String> {
    let bin = find_antigravity_binary()
        .ok_or_else(|| "Antigravity CLI (agy) not found".to_string())?;
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(["usage", "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let output = tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .map_err(|_| "Timed out running agy usage".to_string())?
        .map_err(|e| format!("Failed to run agy usage: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let first = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("agy usage failed");
        return Err(first.trim().to_string());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let body: Value = serde_json::from_str(stdout.trim())
        .or_else(|_| {
            // If any non-JSON preamble was printed, parse the last JSON line.
            stdout
                .lines()
                .rev()
                .find(|l| l.trim_start().starts_with('{'))
                .ok_or_else(|| "Empty response from agy usage".to_string())
                .and_then(|l| serde_json::from_str(l).map_err(|e| e.to_string()))
        })
        .map_err(|e| format!("Invalid JSON from agy usage: {e}"))?;
    Ok(parse_antigravity_usage_json(&body))
}

fn parse_antigravity_usage_json(body: &Value) -> Vec<LimitWindow> {
    let mut windows = Vec::new();
    let Some(groups) = body["command"]["data"]["groups"].as_array() else {
        return windows;
    };
    for group in groups {
        let raw_group = group["name"].as_str().unwrap_or("");
        let short_group = raw_group
            .trim()
            .strip_suffix(" Models")
            .or_else(|| raw_group.trim().strip_suffix(" models"))
            .unwrap_or(raw_group.trim())
            .replace(" and ", " & ");
        let Some(buckets) = group["buckets"].as_array() else {
            continue;
        };
        for bucket in buckets {
            let Some(frac) = bucket["remaining_fraction"].as_f64() else {
                continue;
            };
            let remaining_pct = (frac * 100.0).clamp(0.0, 100.0);
            let win_key = bucket["window"].as_str().unwrap_or("");
            let (win_label, window_secs) = match win_key {
                "weekly" => ("Weekly", Some(7 * 86400u64)),
                "5h" => ("5h", Some(5 * 3600u64)),
                other if !other.is_empty() => (other, None),
                _ => (bucket["name"].as_str().unwrap_or("Quota"), None),
            };
            let label = if short_group.is_empty() {
                win_label.to_string()
            } else {
                format!("{win_label} · {short_group}")
            };
            // `1970-01-01T00:00:00Z` (ts == 0) indicates full / unused quota with no active timer.
            let resets_at = parse_iso_timestamp(bucket.get("reset_time")).filter(|&ts| ts > 0);
            windows.push(LimitWindow {
                label,
                remaining_pct,
                used_pct: (100.0 - remaining_pct).clamp(0.0, 100.0),
                resets_at,
                window_secs,
                extra: None,
            });
        }
    }
    windows
}

async fn fetch_codex_limits(fallback: Option<Vec<LimitWindow>>) -> ProviderLimits {
    match fetch_codex_limits_api().await {
        Ok(windows) if !windows.is_empty() => ProviderLimits {
            agent: "codex".into(),
            windows,
            status: LimitStatus::Ok,
        },
        Ok(_) => {
            if let Some(fb) = fallback.filter(|w| !w.is_empty()) {
                ProviderLimits { agent: "codex".into(), windows: fb, status: LimitStatus::Ok }
            } else {
                ProviderLimits {
                    agent: "codex".into(),
                    windows: Vec::new(),
                    status: LimitStatus::Unavailable("No active Codex rate-limit window".into()),
                }
            }
        }
        Err(err) => {
            if let Some(fb) = fallback.filter(|w| !w.is_empty()) {
                ProviderLimits { agent: "codex".into(), windows: fb, status: LimitStatus::Ok }
            } else {
                ProviderLimits {
                    agent: "codex".into(),
                    windows: Vec::new(),
                    status: LimitStatus::Unavailable(err),
                }
            }
        }
    }
}

fn read_codex_auth() -> Option<(String, Option<String>)> {
    let user_home = crate::paths::user_home();
    let mut candidates = Vec::new();
    if let Some(custom) = crate::agl_bridge::original_agent_env("CODEX_HOME") {
        candidates.push(PathBuf::from(custom).join("auth.json"));
    }
    candidates.push(user_home.join(".codex").join("auth.json"));
    candidates.push(agl::config::home().join("agents").join("codex").join("auth.json"));

    for path in candidates {
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { continue };
        if let Some(token) = v["tokens"]["access_token"].as_str().filter(|s| !s.is_empty()) {
            let account_id = v["tokens"]["account_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            return Some((token.to_string(), account_id));
        }
    }
    None
}

async fn fetch_codex_limits_api() -> Result<Vec<LimitWindow>, String> {
    let Some((token, account_id)) = read_codex_auth() else {
        return Err("Sign in to Codex with ChatGPT to view live limits".into());
    };
    let client = reqwest::Client::builder()
        .timeout(LIMIT_HTTP_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let mut req = client
        .get("https://chatgpt.com/backend-api/wham/usage")
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .header("User-Agent", "codex-cli");
    if let Some(id) = account_id {
        req = req.header("ChatGPT-Account-Id", id);
    }
    let resp = req.send().await.map_err(|e| format!("Network error: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Codex usage API returned HTTP {}", resp.status().as_u16()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    Ok(parse_codex_api_usage(&body))
}

/// Format Codex's `credits` object (`{ unlimited, balance }`) into a clean
/// human-readable number without trailing zeros (e.g. `"62500.0000000000"` -> `"62,500"`).
fn format_credit_balance(credits: &Value) -> Option<String> {
    let obj = credits.as_object()?;
    if obj.get("unlimited").and_then(Value::as_bool) == Some(true) {
        return Some("∞".to_string());
    }
    let val = obj.get("balance").and_then(|b| {
        b.as_f64()
            .or_else(|| b.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    })?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    if (val - val.round()).abs() < 1e-6 {
        Some(format_with_commas(val.round() as u64))
    } else {
        let s = format!("{val:.2}");
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        Some(trimmed.to_string())
    }
}

fn parse_codex_api_usage(body: &Value) -> Vec<LimitWindow> {
    let mut windows = Vec::new();
    let credits_label = body.get("credits").and_then(format_credit_balance);

    let push_window = |windows: &mut Vec<LimitWindow>, w: &Value, prefix: Option<&str>, attach_credits: bool| {
        if !w.is_object() {
            return;
        }
        let Some(used) = w["used_percent"].as_f64() else { return };
        let used_pct = used.clamp(0.0, 100.0);
        let window_secs = w["limit_window_seconds"].as_u64();
        let base_label = match window_secs {
            Some(s) if s >= 6 * 86400 => "Weekly",
            Some(s) if s <= 12 * 3600 => "Session",
            _ => "Quota",
        };
        let label = match prefix {
            Some(p) if !p.is_empty() => format!("{base_label} · {p}"),
            _ => base_label.to_string(),
        };
        let resets_at = w["reset_at"].as_i64().or_else(|| {
            w["reset_after_seconds"]
                .as_i64()
                .map(|s| Utc::now().timestamp() + s)
        });
        windows.push(LimitWindow {
            label,
            remaining_pct: (100.0 - used_pct).clamp(0.0, 100.0),
            used_pct,
            resets_at,
            window_secs,
            extra: if attach_credits { credits_label.clone() } else { None },
        });
    };

    if let Some(rl) = body.get("rate_limit").filter(|r| r.is_object()) {
        let has_secondary = rl.get("secondary_window").is_some_and(|w| w.is_object());
        push_window(&mut windows, &rl["primary_window"], None, !has_secondary);
        push_window(&mut windows, &rl["secondary_window"], None, true);
    }

    if let Some(extra) = body.get("additional_rate_limits").and_then(Value::as_array) {
        for item in extra {
            let name = item["limit_name"].as_str().unwrap_or("");
            if let Some(rl) = item.get("rate_limit").filter(|r| r.is_object()) {
                push_window(&mut windows, &rl["primary_window"], Some(name), false);
                push_window(&mut windows, &rl["secondary_window"], Some(name), false);
            }
        }
    }

    windows
}

async fn fetch_claude_limits(cached: Option<&CachedProviderLimits>) -> ProviderLimits {
    let now = Utc::now().timestamp();
    match fetch_claude_limits_api().await {
        Ok(windows) if !windows.is_empty() => ProviderLimits {
            agent: "claude".into(),
            windows,
            status: LimitStatus::Ok,
        },
        Ok(_) => ProviderLimits {
            agent: "claude".into(),
            windows: Vec::new(),
            status: LimitStatus::Unavailable("No active Claude rate-limit window".into()),
        },
        Err(ClaudeFetchError::RateLimited(retry_secs)) => {
            let prev_limits = cached.and_then(|c| c.limits.clone());
            store_cached_limits(
                "claude",
                CachedProviderLimits {
                    fetched_at: now,
                    retry_after: Some(now + retry_secs.clamp(30, 300)),
                    limits: prev_limits.clone(),
                },
            );
            if let Some(limits) = prev_limits {
                return limits;
            }
            ProviderLimits {
                agent: "claude".into(),
                windows: Vec::new(),
                status: LimitStatus::Unavailable(
                    "Claude quota API is temporarily rate-limited — try again shortly".into(),
                ),
            }
        }
        Err(ClaudeFetchError::Other(err)) => ProviderLimits {
            agent: "claude".into(),
            windows: Vec::new(),
            status: LimitStatus::Unavailable(err),
        },
    }
}

enum ClaudeFetchError {
    RateLimited(i64),
    Other(String),
}

fn read_claude_oauth_token() -> Option<String> {
    // Extract `(access_token, expires_at_ms)` from a Claude credentials JSON blob.
    let parse_json = |text: &str| -> Option<(String, i64)> {
        let v: Value = serde_json::from_str(text.trim()).ok()?;
        let token = v["claudeAiOauth"]["accessToken"]
            .as_str()
            .or_else(|| v["accessToken"].as_str())
            .filter(|s| !s.is_empty())?
            .to_owned();
        let expires_at = v["claudeAiOauth"]["expiresAt"]
            .as_i64()
            .or_else(|| v["expiresAt"].as_i64())
            .unwrap_or(0);
        Some((token, expires_at))
    };

    let mut candidates: Vec<(String, i64, bool)> = Vec::new();

    // On macOS, Claude Code keeps its active refreshed token in the Keychain;
    // collect it alongside file-backed credentials so we always pick the freshest token
    // (avoiding stale `~/.claude/.credentials.json` files left from older versions).
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = crate::command("security")
            .args(["find-generic-password", "-s", "Claude Code-credentials", "-w"])
            .output()
            && out.status.success()
            && let Ok(text) = String::from_utf8(out.stdout)
            && let Some((token, exp)) = parse_json(&text)
        {
            candidates.push((token, exp, true));
        }
    }

    let user_home = crate::paths::user_home();
    let mut paths = Vec::new();
    if let Some(custom) = crate::agl_bridge::original_agent_env("CLAUDE_CONFIG_DIR") {
        paths.push(PathBuf::from(custom).join(".credentials.json"));
    }
    paths.push(user_home.join(".claude").join(".credentials.json"));
    paths.push(agl::config::home().join("agents").join("claude").join(".credentials.json"));
    for path in paths {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Some((token, exp)) = parse_json(&text)
        {
            candidates.push((token, exp, false));
        }
    }

    // Pick the candidate with the newest `expiresAt`, preferring Keychain on ties.
    candidates
        .into_iter()
        .max_by_key(|(_, exp, is_keychain)| (*exp, *is_keychain))
        .map(|(token, _, _)| token)
}

async fn fetch_claude_limits_api() -> Result<Vec<LimitWindow>, ClaudeFetchError> {
    let token = tokio::task::spawn_blocking(read_claude_oauth_token)
        .await
        .ok()
        .flatten()
        .ok_or_else(|| {
            ClaudeFetchError::Other(
                "Sign in to Claude Code with Claude.ai to view live limits".to_string(),
            )
        })?;

    let client = reqwest::Client::builder()
        .timeout(LIMIT_HTTP_TIMEOUT)
        .build()
        .map_err(|e| ClaudeFetchError::Other(e.to_string()))?;
    let resp = client
        .get("https://api.anthropic.com/api/oauth/usage")
        .header("Authorization", format!("Bearer {token}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("User-Agent", "claude-code/2.1.0")
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| ClaudeFetchError::Other(format!("Network error: {e}")))?;
    if resp.status().as_u16() == 429 {
        let retry_secs = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(60);
        return Err(ClaudeFetchError::RateLimited(retry_secs));
    }
    if !resp.status().is_success() {
        return Err(ClaudeFetchError::Other(format!(
            "Claude usage API returned HTTP {}",
            resp.status().as_u16()
        )));
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|e| ClaudeFetchError::Other(e.to_string()))?;
    Ok(parse_claude_api_usage(&body))
}

fn prettify_claude_scope_key(raw: &str) -> String {
    raw.split(['_', '-'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn claude_limit_scope_label(item: &Value) -> Option<String> {
    let scope = item.get("scope");
    if let Some(scope) = scope {
        if let Some(model) = scope.get("model") {
            if let Some(name) = model
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(name.to_string());
            }
            if let Some(id) = model
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(prettify_claude_scope_key(id));
            }
            if let Some(s) = model.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return Some(prettify_claude_scope_key(s));
            }
        }
        if let Some(surface) = scope.get("surface") {
            if let Some(name) = surface
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(name.to_string());
            }
            if let Some(s) = surface.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return Some(prettify_claude_scope_key(s));
            }
        }
    }
    item.get("display_name")
        .or_else(|| item.get("label"))
        .or_else(|| item.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_claude_api_usage(body: &Value) -> Vec<LimitWindow> {
    let mut windows: Vec<LimitWindow> = Vec::new();
    let upsert_window = |windows: &mut Vec<LimitWindow>, win: LimitWindow| {
        if let Some(existing) = windows
            .iter_mut()
            .find(|w| w.label.eq_ignore_ascii_case(&win.label))
        {
            if existing.resets_at.is_none() && win.resets_at.is_some() {
                existing.resets_at = win.resets_at;
            }
            if existing.window_secs.is_none() && win.window_secs.is_some() {
                existing.window_secs = win.window_secs;
            }
            if existing.extra.is_none() && win.extra.is_some() {
                existing.extra = win.extra;
            }
        } else {
            windows.push(win);
        }
    };

    let parse_bucket = |obj: &Value, label: String, window_secs: Option<u64>| -> Option<LimitWindow> {
        let used = obj["utilization"]
            .as_f64()
            .or_else(|| obj["percent"].as_f64())
            .or_else(|| obj["used_percentage"].as_f64())?
            .clamp(0.0, 100.0);
        let resets_at = parse_iso_timestamp(obj.get("resets_at").or_else(|| obj.get("reset_at")));
        Some(LimitWindow {
            label,
            remaining_pct: (100.0 - used).clamp(0.0, 100.0),
            used_pct: used,
            resets_at,
            window_secs,
            extra: None,
        })
    };

    if let Some(w) = parse_bucket(&body["five_hour"], "Session".into(), Some(5 * 3600)) {
        upsert_window(&mut windows, w);
    }
    if let Some(w) = parse_bucket(&body["seven_day"], "Weekly".into(), Some(7 * 86400)) {
        upsert_window(&mut windows, w);
    }
    if let Some(map) = body.as_object() {
        let mut extras: BTreeMap<String, &Value> = BTreeMap::new();
        for (k, v) in map {
            if let Some(suffix) = k.strip_prefix("seven_day_")
                && v.is_object()
                && (v["utilization"].is_number()
                    || v["percent"].is_number()
                    || v["used_percentage"].is_number())
            {
                extras.insert(suffix.to_string(), v);
            }
        }
        for (suffix, v) in extras {
            let pretty = prettify_claude_scope_key(&suffix);
            if let Some(w) = parse_bucket(v, format!("Weekly · {pretty}"), Some(7 * 86400)) {
                upsert_window(&mut windows, w);
            }
        }
    }

    // Newer Anthropic `/api/oauth/usage` responses include a unified `limits[]` array
    // (including model-scoped buckets like `weekly_scoped` for Fable, even when
    // `is_active` is false because another window is the currently binding limit).
    if let Some(limits) = body.get("limits").and_then(Value::as_array) {
        for item in limits {
            let kind = item
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let group = item
                .get("group")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let scope_label = claude_limit_scope_label(item);
            let explicit_secs = item
                .get("window_seconds")
                .or_else(|| item.get("limit_window_seconds"))
                .and_then(Value::as_u64);

            let (label, default_secs) = match kind {
                "session" | "five_hour" => ("Session".to_string(), Some(5 * 3600)),
                "weekly_all" | "weekly" | "seven_day" => ("Weekly".to_string(), Some(7 * 86400)),
                "weekly_scoped" => {
                    let lbl = match scope_label {
                        Some(scope) => format!("Weekly · {scope}"),
                        None => "Weekly".to_string(),
                    };
                    (lbl, Some(7 * 86400))
                }
                "session_scoped" => {
                    let lbl = match scope_label {
                        Some(scope) => format!("Session · {scope}"),
                        None => "Session".to_string(),
                    };
                    (lbl, Some(5 * 3600))
                }
                _ => {
                    let default_secs = match group {
                        "session" => Some(5 * 3600),
                        "weekly" => Some(7 * 86400),
                        _ => None,
                    };
                    let lbl = match (group, scope_label) {
                        ("weekly", Some(scope)) => format!("Weekly · {scope}"),
                        ("session", Some(scope)) => format!("Session · {scope}"),
                        (_, Some(scope)) => scope,
                        (_, None) if !kind.is_empty() => prettify_claude_scope_key(kind),
                        _ => continue,
                    };
                    (lbl, default_secs)
                }
            };

            if let Some(w) = parse_bucket(item, label, explicit_secs.or(default_secs)) {
                upsert_window(&mut windows, w);
            }
        }
    }

    if let Some(extra) = body.get("extra_usage").filter(|e| e["is_enabled"].as_bool() == Some(true))
        && let Some(used) = extra["utilization"].as_f64()
    {
        let used_pct = used.clamp(0.0, 100.0);
        let detail = extra["used_credits"]
            .as_f64()
            .zip(extra["monthly_limit"].as_f64())
            .map(|(u, l)| format!("${:.2} / ${:.0}", u / 100.0, l / 100.0));
        upsert_window(
            &mut windows,
            LimitWindow {
                label: "Extra usage".into(),
                remaining_pct: (100.0 - used_pct).clamp(0.0, 100.0),
                used_pct,
                resets_at: parse_iso_timestamp(
                    extra.get("resets_at").or_else(|| extra.get("reset_at")),
                ),
                window_secs: None,
                extra: detail,
            },
        );
    }
    windows
}

async fn fetch_gemini_limits() -> ProviderLimits {
    match fetch_gemini_limits_api().await {
        Ok(windows) if !windows.is_empty() => ProviderLimits {
            agent: "gemini".into(),
            windows,
            status: LimitStatus::Ok,
        },
        Ok(_) => ProviderLimits {
            agent: "gemini".into(),
            windows: Vec::new(),
            status: LimitStatus::Unavailable("No active Gemini quota buckets".into()),
        },
        Err(err) => ProviderLimits {
            agent: "gemini".into(),
            windows: Vec::new(),
            status: LimitStatus::Unavailable(err),
        },
    }
}

async fn fetch_gemini_limits_api() -> Result<Vec<LimitWindow>, String> {
    let creds_path = crate::paths::user_home().join(".gemini").join("oauth_creds.json");
    let bytes = std::fs::read(&creds_path)
        .map_err(|_| "Sign in to Gemini CLI with Google OAuth to view live limits".to_string())?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let token = v["access_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "No Gemini OAuth token found".to_string())?;

    let client = reqwest::Client::builder()
        .timeout(LIMIT_HTTP_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .post("https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota")
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await
        .map_err(|e| format!("Network error: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Gemini quota API returned HTTP {}", resp.status().as_u16()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    let mut by_model: BTreeMap<String, LimitWindow> = BTreeMap::new();
    if let Some(buckets) = body["buckets"].as_array() {
        for b in buckets {
            let Some(frac) = b["remainingFraction"].as_f64() else { continue };
            let remaining_pct = (frac * 100.0).clamp(0.0, 100.0);
            let model_id = b["modelId"].as_str().unwrap_or("Daily");
            let resets_at = parse_iso_timestamp(b.get("resetTime"));
            by_model
                .entry(model_id.to_string())
                .and_modify(|existing| {
                    if remaining_pct < existing.remaining_pct {
                        existing.remaining_pct = remaining_pct;
                        existing.used_pct = 100.0 - remaining_pct;
                        existing.resets_at = resets_at;
                    }
                })
                .or_insert(LimitWindow {
                    label: format!("Daily · {model_id}"),
                    remaining_pct,
                    used_pct: (100.0 - remaining_pct).clamp(0.0, 100.0),
                    resets_at,
                    window_secs: Some(86400),
                    extra: None,
                });
        }
    }
    Ok(by_model.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pricing_handles_known_and_unpriced_models() {
        assert!(model_pricing("claude-sonnet-4-6").is_some());
        assert!(model_pricing("claude-opus-4-6").is_some());
        assert!(model_pricing("gpt-5.4").is_some());
        assert!(model_pricing("gpt-6-astra").is_some());
        assert!(model_pricing("gemini-2.5-pro").is_some());
        assert!(model_pricing("antigravity-model-1532").is_none());
        assert!(model_pricing("unknown").is_none());
    }

    #[test]
    fn aggregate_computes_totals_and_cache_savings() {
        let now = 1_770_000_000;
        let snap = DeviceUsageSnapshot {
            device_id: None,
            device_name: "Mac".into(),
            events: vec![
                UsageEvent {
                    timestamp: now - 1800,
                    agent: "codex".into(),
                    model: "gpt-5.4".into(),
                    session_id: "s1".into(),
                    uncached_input: 1_000_000,
                    cache_read: 4_000_000,
                    cache_write: 0,
                    output: 100_000,
                },
                UsageEvent {
                    timestamp: now - 900,
                    agent: "antigravity".into(),
                    model: "antigravity-model-1532".into(),
                    session_id: "a1".into(),
                    uncached_input: 500_000,
                    cache_read: 2_000_000,
                    cache_write: 0,
                    output: 50_000,
                },
            ],
            limits: Vec::new(),
            collected_at: now,
        };
        let agg = aggregate_usage(
            &[snap],
            None,
            &["codex".into(), "antigravity".into()],
            None,
            UsageRange::Past24h,
            now,
        );
        assert_eq!(agg.total_sessions, 2);
        assert_eq!(agg.total_tokens, 7_650_000);
        assert_eq!(agg.cached_input, 6_000_000);
        assert_eq!(agg.uncached_input, 1_500_000);
        assert_eq!(agg.output, 150_000);
        // gpt-5.4: 1M * $2.50 + 4M * $0.25 + 0.1M * $15.0 = $2.50 + $1.00 + $1.50 = $5.00
        assert!((agg.total_cost.total() - 5.0).abs() < 1e-6);
        // cache savings: 4M * ($2.50 - $0.25) = $9.00
        assert!((agg.total_cost.cache_savings - 9.0).abs() < 1e-6);
        assert_eq!(agg.providers.len(), 2);
        assert_eq!(agg.buckets.len(), 24);
        assert_eq!(agg.models.len(), 2);
    }

    #[test]
    fn parse_codex_and_claude_api_limits() {
        let claude = serde_json::json!({
            "five_hour": { "utilization": 23.0, "resets_at": "2026-12-05T06:00:00Z" },
            "seven_day": { "utilization": 77.0, "resets_at": "2026-12-10T00:00:00Z" },
            "seven_day_sonnet": { "utilization": 58.0, "resets_at": "2026-12-10T00:00:00Z" }
        });
        let cw = parse_claude_api_usage(&claude);
        assert_eq!(cw.len(), 3);
        assert_eq!(cw[0].label, "Session");
        assert!((cw[0].remaining_pct - 77.0).abs() < 1e-6);
        assert_eq!(cw[1].label, "Weekly");
        assert!((cw[1].remaining_pct - 23.0).abs() < 1e-6);
        assert_eq!(cw[2].label, "Weekly · Sonnet");
        assert!((cw[2].remaining_pct - 42.0).abs() < 1e-6);

        // Hybrid legacy + unified `limits[]` with model-scoped Fable (even when is_active=false)
        let claude_fable = serde_json::json!({
            "five_hour": { "utilization": 20.0, "resets_at": "2026-12-09T12:00:00Z" },
            "seven_day": { "utilization": 41.0, "resets_at": "2026-12-15T18:59:59Z" },
            "seven_day_sonnet": { "utilization": 10.0, "resets_at": "2026-12-15T18:59:59Z" },
            "limits": [
                {
                    "kind": "session",
                    "group": "session",
                    "percent": 20,
                    "resets_at": "2026-12-09T12:00:00Z",
                    "is_active": true
                },
                {
                    "kind": "weekly_all",
                    "group": "weekly",
                    "percent": 41,
                    "resets_at": "2026-12-15T18:59:59Z",
                    "is_active": false
                },
                {
                    "kind": "weekly_scoped",
                    "group": "weekly",
                    "percent": 10,
                    "resets_at": "2026-12-15T18:59:59Z",
                    "scope": { "model": { "id": null, "display_name": "Sonnet" }, "surface": null },
                    "is_active": false
                },
                {
                    "kind": "weekly_scoped",
                    "group": "weekly",
                    "percent": 44,
                    "resets_at": "2026-12-16T15:00:00+00:00",
                    "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null },
                    "severity": "normal",
                    "is_active": false
                }
            ]
        });
        let fw = parse_claude_api_usage(&claude_fable);
        assert_eq!(fw.len(), 4);
        assert_eq!(fw[0].label, "Session");
        assert_eq!(fw[1].label, "Weekly");
        assert_eq!(fw[2].label, "Weekly · Sonnet");
        assert_eq!(fw[3].label, "Weekly · Fable");
        assert!((fw[3].remaining_pct - 56.0).abs() < 1e-6);
        assert!(fw[3].resets_at.is_some());
        assert_eq!(fw[3].window_secs, Some(7 * 86400));

        // Pure `limits[]`-only payload (without legacy five_hour / seven_day keys)
        let claude_limits_only = serde_json::json!({
            "limits": [
                {
                    "kind": "session",
                    "percent": 15.5,
                    "resets_at": "2026-12-09T14:00:00Z"
                },
                {
                    "kind": "weekly_all",
                    "percent": 30.0,
                    "resets_at": "2026-12-15T00:00:00Z"
                },
                {
                    "kind": "weekly_scoped",
                    "percent": 78,
                    "resets_at": "2026-12-16T08:59:59+00:00",
                    "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null },
                    "is_active": true
                }
            ]
        });
        let lw = parse_claude_api_usage(&claude_limits_only);
        assert_eq!(lw.len(), 3);
        assert_eq!(lw[0].label, "Session");
        assert!((lw[0].remaining_pct - 84.5).abs() < 1e-6);
        assert_eq!(lw[1].label, "Weekly");
        assert!((lw[1].remaining_pct - 70.0).abs() < 1e-6);
        assert_eq!(lw[2].label, "Weekly · Fable");
        assert!((lw[2].remaining_pct - 22.0).abs() < 1e-6);
        assert!(lw[2].resets_at.is_some());

        let codex = serde_json::json!({
            "rate_limit": {
                "secondary_window": {
                    "used_percent": 8.0,
                    "limit_window_seconds": 604800,
                    "reset_at": 1770500000
                }
            },
            "credits": { "balance": "62500.0000000000" }
        });
        let kw = parse_codex_api_usage(&codex);
        assert_eq!(kw.len(), 1);
        assert_eq!(kw[0].label, "Weekly");
        assert!((kw[0].remaining_pct - 92.0).abs() < 1e-6);
        assert_eq!(kw[0].extra.as_deref(), Some("62,500"));

        let agy = serde_json::json!({
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                { "window": "weekly", "remaining_fraction": 0.4368, "reset_time": "2026-12-09T06:57:14Z" },
                                { "window": "5h", "remaining_fraction": 0.9341, "reset_time": "2026-12-05T06:21:53Z" }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                { "window": "weekly", "remaining_fraction": 1.0, "reset_time": "1970-01-01T00:00:00Z" }
                            ]
                        }
                    ]
                }
            }
        });
        let aw = parse_antigravity_usage_json(&agy);
        assert_eq!(aw.len(), 3);
        assert_eq!(aw[0].label, "Weekly · Gemini");
        assert!((aw[0].remaining_pct - 43.68).abs() < 1e-3);
        assert!(aw[0].resets_at.is_some());
        assert_eq!(aw[1].label, "5h · Gemini");
        assert_eq!(aw[2].label, "Weekly · Claude & GPT");
        assert!((aw[2].remaining_pct - 100.0).abs() < 1e-6);
        assert!(aw[2].resets_at.is_none());

        let grok = serde_json::json!({
            "creditUsagePercent": 1.0,
            "currentPeriod": {
                "type": "USAGE_PERIOD_TYPE_WEEKLY",
                "start": "2026-12-02T04:57:59.325+00:00",
                "end": "2026-12-09T04:57:59.325+00:00"
            },
            "prepaidBalance": { "val": 0 }
        });
        let gw = parse_grok_billing_config(&grok);
        assert_eq!(gw.len(), 1);
        assert_eq!(gw[0].label, "Weekly");
        assert!((gw[0].remaining_pct - 99.0).abs() < 1e-6);
        assert_eq!(gw[0].window_secs, Some(7 * 86400));
        assert!(gw[0].resets_at.is_some());
        assert!(gw[0].extra.is_none());
    }

    #[test]
    fn formatting_helpers_match_expected_precision() {
        assert_eq!(format_usd(0.0), "$0.00");
        assert_eq!(format_usd(90.69), "$90.69");
        assert_eq!(format_usd(1566.58), "$1,566.58");
        assert_eq!(format_tokens_compact(950), "950");
        assert_eq!(format_tokens_compact(18_400_000), "18.4M");
        assert_eq!(format_tokens_compact(443_000_000), "443M");
        assert_eq!(format_tokens_compact(2_160_000), "2.16M");
        assert_eq!(format_reset_countdown(Some(1000 + 5 * 86400 + 6 * 3600), 1000), "5d 6h");
        assert_eq!(format_reset_countdown(Some(1000), 1000), "resets now");
    }

    #[test]
    fn parsers_deduplicate_codex_claude_and_antigravity_logs() {
        let dir = std::env::temp_dir().join(format!("codeany-usage-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // Codex rollout JSONL with duplicate cumulative token_count frame + rate_limits
        let codex_path = dir.join("codex.jsonl");
        std::fs::write(
            &codex_path,
            concat!(
                r#"{"timestamp":"2026-12-05T01:00:00Z","type":"session_meta","payload":{"id":"codex-s1"}}"#, "\n",
                r#"{"timestamp":"2026-12-05T01:00:01Z","type":"turn_context","payload":{"model":"gpt-5.4"}}"#, "\n",
                r#"{"timestamp":"2026-12-05T01:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":100}},"rate_limits":{"secondary":{"used_percent":12.0,"window_minutes":10080,"resets_at":1796500000}}}}"#, "\n",
                r#"{"timestamp":"2026-12-05T01:01:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"output_tokens":100}}}}"#, "\n",
                r#"{"timestamp":"2026-12-05T01:02:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2500,"cached_input_tokens":1400,"output_tokens":250}}}}"#, "\n",
            ),
        )
        .unwrap();
        let mut codex_events = Vec::new();
        let mut codex_rl = None;
        parse_codex_file(&codex_path, 0, &mut codex_events, &mut codex_rl);
        assert_eq!(codex_events.len(), 2);
        assert_eq!(codex_events[0].uncached_input, 600);
        assert_eq!(codex_events[0].cache_read, 400);
        assert_eq!(codex_events[0].output, 100);
        assert_eq!(codex_events[1].uncached_input, 500);
        assert_eq!(codex_events[1].cache_read, 1000);
        assert_eq!(codex_events[1].output, 150);
        assert!(codex_rl.is_some());

        // Claude JSONL with duplicate streaming message id
        let claude_path = dir.join("claude.jsonl");
        std::fs::write(
            &claude_path,
            concat!(
                r#"{"type":"assistant","timestamp":"2026-12-05T01:00:00Z","sessionId":"c1","requestId":"r1","message":{"id":"m1","model":"claude-sonnet-4-6","usage":{"input_tokens":20,"cache_creation_input_tokens":100,"cache_read_input_tokens":500,"output_tokens":10}}}"#, "\n",
                r#"{"type":"assistant","timestamp":"2026-12-05T01:00:02Z","sessionId":"c1","requestId":"r1","message":{"id":"m1","model":"claude-sonnet-4-6","usage":{"input_tokens":20,"cache_creation_input_tokens":100,"cache_read_input_tokens":500,"output_tokens":240}}}"#, "\n",
            ),
        )
        .unwrap();
        let mut deduped = HashMap::new();
        let mut undeduped = Vec::new();
        parse_claude_file(&claude_path, 0, &mut deduped, &mut undeduped);
        assert_eq!(deduped.len(), 1);
        let ce = deduped.values().next().unwrap();
        assert_eq!((ce.uncached_input, ce.cache_write, ce.cache_read, ce.output), (20, 100, 500, 240));

        // Antigravity transcript JSONL
        let agy_path = dir.join("transcript.jsonl");
        std::fs::write(
            &agy_path,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-05T01:22:00Z","model":"gemini-4-neon-high","input_tokens":4584,"cache_read_tokens":13344,"output_tokens":444}"#,
        )
        .unwrap();
        let mut agy_events = Vec::new();
        parse_antigravity_transcript(&agy_path, "conv-1", 0, &mut agy_events);
        assert_eq!(agy_events.len(), 1);
        assert_eq!((agy_events[0].uncached_input, agy_events[0].cache_read, agy_events[0].output), (4584, 13344, 444));

        // Grok Build usage.json
        let grok_path = dir.join("usage.json");
        std::fs::write(
            &grok_path,
            r#"{"sessionId":"g1","updatedAt":"2026-12-05T01:00:00Z","turns":[{"turnNumber":1,"endedAt":"2026-12-05T01:00:00Z","modelUsage":{"grok-4.7-build":{"inputTokens":150549,"outputTokens":1708,"cachedReadTokens":117504,"cacheCreationTokens":0}}}]}"#,
        )
        .unwrap();
        let mut grok_events = Vec::new();
        parse_grok_usage_file(&grok_path, 0, &mut grok_events);
        assert_eq!(grok_events.len(), 1);
        assert_eq!(grok_events[0].agent, "grok");
        assert_eq!(grok_events[0].model, "grok-4.7-build");
        assert_eq!((grok_events[0].uncached_input, grok_events[0].cache_read, grok_events[0].output), (33045, 117504, 1708));

        // Incremental file parse cache hits on unchanged file and invalidates on write
        let mut parses = 0usize;
        let (first, _) = cached_parse_file(&grok_path, 0, |p| {
            parses += 1;
            let mut evs = Vec::new();
            parse_grok_usage_file(p, 0, &mut evs);
            (evs, None)
        });
        let (second, _) = cached_parse_file(&grok_path, 0, |p| {
            parses += 1;
            let mut evs = Vec::new();
            parse_grok_usage_file(p, 0, &mut evs);
            (evs, None)
        });
        assert_eq!(parses, 1);
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
