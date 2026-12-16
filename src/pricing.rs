//! Per-model token pricing (USD per million tokens).
//!
//! Built-in rates are Anthropic first-party API list prices. On a Pro/Max
//! subscription these are "what it would have cost on the API" — useful as a
//! relative burn indicator. Rates can be overridden or extended with a JSON
//! file (see `paths::pricing_override_path`):
//!
//! ```json
//! { "opus-5-5": { "input": 4.0, "output": 20.0, "cache_write_5m": 5.0,
//!                 "cache_write_1h": 8.0, "cache_read": 0.2 } }
//! ```

use std::collections::HashMap;

use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct Rates {
    pub input: f64,
    pub output: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
    pub cache_read: f64,
}

impl Rates {
    /// Standard derivation: 5m cache write = 1.25x input, 1h = 2x, read = 0.1x.
    const fn std(input: f64, output: f64) -> Self {
        Self { input, output, cache_write_5m: input * 1.25, cache_write_1h: input * 2.0, cache_read: input * 0.1 }
    }

    const fn with_read(mut self, cache_read: f64) -> Self {
        self.cache_read = cache_read;
        self
    }
}

/// Token buckets of one API response.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub cache_read: u64,
}

impl Usage {
    pub fn cache_write(&self) -> u64 {
        self.cache_write_5m + self.cache_write_1h
    }
    /// Prompt size of this request = what currently sits in the context window.
    pub fn prompt_tokens(&self) -> u64 {
        self.input + self.cache_write() + self.cache_read
    }
    pub fn total(&self) -> u64 {
        self.prompt_tokens() + self.output
    }
}

/// Built-in table, keyed by normalized model id (see [`normalize`]).
/// Ordering doesn't matter: lookup is exact, then by family fallback.
const BUILTIN: &[(&str, Rates)] = &[
    ("fable-5-1", Rates::std(10.0, 50.0).with_read(0.25)),
    ("mythos-5-1", Rates::std(10.0, 50.0).with_read(0.25)),
    ("fable-5", Rates::std(10.0, 50.0)),
    ("mythos-5", Rates::std(10.0, 50.0)),
    ("opus-5-5", Rates::std(4.0, 20.0).with_read(0.20)),
    ("opus-5", Rates::std(5.0, 25.0)),
    ("opus-4-8", Rates::std(5.0, 25.0)),
    ("opus-4-7", Rates::std(5.0, 25.0)),
    ("opus-4-6", Rates::std(5.0, 25.0)),
    ("opus-4-5", Rates::std(5.0, 25.0)),
    ("opus-4-1", Rates::std(15.0, 75.0)),
    ("opus-4", Rates::std(15.0, 75.0)),
    ("sonnet-5-5", Rates::std(2.0, 10.0)),
    ("sonnet-5", Rates::std(2.0, 10.0)),
    ("sonnet-4-6", Rates::std(3.0, 15.0)),
    ("sonnet-4-5", Rates::std(3.0, 15.0)),
    ("sonnet-4", Rates::std(3.0, 15.0)),
    ("3-7-sonnet", Rates::std(3.0, 15.0)),
    ("haiku-5-5", Rates::std(0.10, 0.50)),
    ("haiku-4-5", Rates::std(1.0, 5.0)),
    ("3-5-haiku", Rates::std(0.80, 4.0)),
];

/// Haiku 5.5 is priced higher for prompts above 100K tokens.
const HAIKU_5_5_LONG: Rates = Rates::std(0.50, 2.50);
const HAIKU_5_5_LONG_THRESHOLD: u64 = 100_000;

/// `claude-opus-4-1-20250805` → `opus-4-1`, `us.anthropic.claude-sonnet-4-6[1m]` → `sonnet-4-6`.
pub fn normalize(model: &str) -> String {
    let mut m = model.trim().to_ascii_lowercase();
    if let Some(i) = m.find('[') {
        m.truncate(i);
    }
    if let Some(i) = m.find('@') {
        m.truncate(i);
    }
    if let Some(i) = m.rfind("claude-") {
        m = m[i + "claude-".len()..].to_string();
    }
    // strip `-v1:0` style Bedrock suffixes and `-YYYYMMDD` snapshot dates
    if let Some(i) = m.find("-v1") {
        m.truncate(i);
    }
    if let Some((head, tail)) = m.rsplit_once('-')
        && tail.len() == 8
        && tail.chars().all(|c| c.is_ascii_digit())
    {
        m = head.to_string();
    }
    m
}

#[derive(Debug, Clone, Default)]
pub struct PriceTable {
    overrides: HashMap<String, Rates>,
}

impl PriceTable {
    pub fn load() -> Self {
        let overrides = std::fs::read_to_string(crate::paths::pricing_override_path())
            .ok()
            .and_then(|s| serde_json::from_str::<HashMap<String, Rates>>(&s).ok())
            .map(|m| m.into_iter().map(|(k, v)| (normalize(&k), v)).collect())
            .unwrap_or_default();
        Self { overrides }
    }

    pub fn rates(&self, model: &str, usage: &Usage) -> Option<Rates> {
        let key = normalize(model);
        if let Some(r) = self.overrides.get(&key) {
            return Some(*r);
        }
        if key == "haiku-5-5" && usage.prompt_tokens() > HAIKU_5_5_LONG_THRESHOLD {
            return Some(HAIKU_5_5_LONG);
        }
        if let Some((_, r)) = BUILTIN.iter().find(|(k, _)| *k == key) {
            return Some(*r);
        }
        // Unknown snapshot of a known family: assume the current generation.
        let family = ["fable", "mythos", "opus", "sonnet", "haiku"].into_iter().find(|f| key.contains(f))?;
        let fallback = match family {
            "fable" | "mythos" => "fable-5-1",
            "opus" => "opus-5-5",
            "sonnet" => "sonnet-5-5",
            _ => "haiku-5-5",
        };
        BUILTIN.iter().find(|(k, _)| *k == fallback).map(|(_, r)| *r)
    }

    /// Cost in USD; `0.0` for unknown/synthetic models.
    pub fn cost(&self, model: &str, u: &Usage) -> f64 {
        let Some(r) = self.rates(model, u) else {
            return 0.0;
        };
        (u.input as f64 * r.input
            + u.output as f64 * r.output
            + u.cache_write_5m as f64 * r.cache_write_5m
            + u.cache_write_1h as f64 * r.cache_write_1h
            + u.cache_read as f64 * r.cache_read)
            / 1_000_000.0
    }
}

/// Context window size used for the per-agent fill bar.
/// Can be forced with `--context-limit`.
pub fn default_context_limit(model: &str) -> u64 {
    let key = normalize(model);
    let one_million = ["fable-5", "mythos-5", "opus-5", "sonnet-5", "haiku-5"].iter().any(|p| key.starts_with(p));
    if one_million { 1_000_000 } else { 200_000 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_ids() {
        assert_eq!(normalize("claude-opus-4-1-20250805"), "opus-4-1");
        assert_eq!(normalize("claude-opus-4-20250514"), "opus-4");
        assert_eq!(normalize("claude-sonnet-4-6[1m]"), "sonnet-4-6");
        assert_eq!(normalize("us.anthropic.claude-opus-5-5"), "opus-5-5");
        assert_eq!(normalize("claude-opus-4-5@20251101"), "opus-4-5");
        assert_eq!(normalize("claude-3-5-haiku-20241022"), "3-5-haiku");
    }

    #[test]
    fn computes_cost() {
        let t = PriceTable::default();
        let u = Usage { input: 1_000_000, output: 1_000_000, ..Default::default() };
        assert!((t.cost("claude-opus-5-5", &u) - 24.0).abs() < 1e-9);
        let u = Usage { cache_read: 1_000_000, cache_write_5m: 1_000_000, ..Default::default() };
        assert!((t.cost("claude-sonnet-4-6", &u) - (0.3 + 3.75)).abs() < 1e-9);
        assert_eq!(t.cost("<synthetic>", &u), 0.0);
    }

    #[test]
    fn haiku_long_context_tier() {
        let t = PriceTable::default();
        let short = Usage { input: 50_000, ..Default::default() };
        let long = Usage { input: 200_000, ..Default::default() };
        assert!((t.cost("claude-haiku-5-5", &short) - 0.005).abs() < 1e-9);
        assert!((t.cost("claude-haiku-5-5", &long) - 0.1).abs() < 1e-9);
    }

    #[test]
    fn family_fallback() {
        let t = PriceTable::default();
        let u = Usage { input: 1_000_000, ..Default::default() };
        assert!((t.cost("claude-opus-9-9", &u) - 4.0).abs() < 1e-9);
    }
}
