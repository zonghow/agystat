use crate::discovery::home_dir;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::sync::OnceLock;

/// Official API pricing in USD per 1,000,000 tokens.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ModelRate {
    pub input_per_m: f64,
    pub cache_read_per_m: f64,
    pub output_per_m: f64,
    /// Optional high-context tier threshold (total input tokens > threshold)
    #[serde(default)]
    pub tier_threshold: Option<u64>,
    #[serde(default)]
    pub input_per_m_above: Option<f64>,
    #[serde(default)]
    pub cache_read_per_m_above: Option<f64>,
    #[serde(default)]
    pub output_per_m_above: Option<f64>,
}

impl ModelRate {
    pub const fn flat(input_per_m: f64, cache_read_per_m: f64, output_per_m: f64) -> Self {
        Self {
            input_per_m,
            cache_read_per_m,
            output_per_m,
            tier_threshold: None,
            input_per_m_above: None,
            cache_read_per_m_above: None,
            output_per_m_above: None,
        }
    }

    pub const fn tiered(
        input_per_m: f64,
        cache_read_per_m: f64,
        output_per_m: f64,
        threshold: u64,
        input_above: f64,
        cache_above: f64,
        output_above: f64,
    ) -> Self {
        Self {
            input_per_m,
            cache_read_per_m,
            output_per_m,
            tier_threshold: Some(threshold),
            input_per_m_above: Some(input_above),
            cache_read_per_m_above: Some(cache_above),
            output_per_m_above: Some(output_above),
        }
    }

    /// Compute `(input_usd, cache_usd, output_usd, cache_saved_usd)` for a single call.
    #[inline]
    pub fn calc_cost(&self, input_tokens: u64, cache_read_tokens: u64, output_tokens: u64) -> (f64, f64, f64, f64) {
        let above = self
            .tier_threshold
            .is_some_and(|th| input_tokens + cache_read_tokens > th);
        let in_rate = if above {
            self.input_per_m_above.unwrap_or(self.input_per_m)
        } else {
            self.input_per_m
        };
        let cr_rate = if above {
            self.cache_read_per_m_above.unwrap_or(self.cache_read_per_m)
        } else {
            self.cache_read_per_m
        };
        let out_rate = if above {
            self.output_per_m_above.unwrap_or(self.output_per_m)
        } else {
            self.output_per_m
        };

        let in_usd = (input_tokens as f64) * in_rate / 1_000_000.0;
        let cr_usd = (cache_read_tokens as f64) * cr_rate / 1_000_000.0;
        let out_usd = (output_tokens as f64) * out_rate / 1_000_000.0;
        let saved_usd = (cache_read_tokens as f64) * (in_rate - cr_rate).max(0.0) / 1_000_000.0;
        (in_usd, cr_usd, out_usd, saved_usd)
    }

    pub fn short_label(&self) -> String {
        format!(
            "{}/{}/{}",
            fmt_rate(self.input_per_m),
            fmt_rate(self.cache_read_per_m),
            fmt_rate(self.output_per_m)
        )
    }
}

fn fmt_rate(r: f64) -> String {
    if (r - r.round()).abs() < 1e-6 {
        format!("{:.0}", r)
    } else if ((r * 10.0) - (r * 10.0).round()).abs() < 1e-6 {
        format!("{:.1}", r)
    } else if ((r * 100.0) - (r * 100.0).round()).abs() < 1e-6 {
        format!("{:.2}", r)
    } else {
        format!("{:.3}", r)
    }
}

#[derive(Debug, Deserialize)]
struct UserPriceConfig {
    #[serde(default)]
    model_prices: HashMap<String, UserRateSpec>,
}

#[derive(Debug, Deserialize)]
struct UserRateSpec {
    input: f64,
    cache_read: f64,
    output: f64,
}

static USER_OVERRIDES: OnceLock<HashMap<String, ModelRate>> = OnceLock::new();
static T3_RATES_FALLBACK: OnceLock<HashMap<String, ModelRate>> = OnceLock::new();

fn user_overrides() -> &'static HashMap<String, ModelRate> {
    USER_OVERRIDES.get_or_init(|| {
        let mut map = HashMap::new();
        let path = home_dir().join(".config/agystat/config.json");
        if let Ok(text) = fs::read_to_string(&path)
            && let Ok(cfg) = serde_json::from_str::<UserPriceConfig>(&text)
        {
            for (k, v) in cfg.model_prices {
                map.insert(
                    k.to_ascii_lowercase(),
                    ModelRate::flat(v.input, v.cache_read, v.output),
                );
            }
        }
        map
    })
}

/// Lazily loads `~/.t3/userdata/usage-model-rates.json` ONLY if a model is not matched
/// by user overrides or the built-in official pricing table (0ms cost on normal startup).
fn fallback_t3_rates() -> &'static HashMap<String, ModelRate> {
    T3_RATES_FALLBACK.get_or_init(|| {
        let mut map = HashMap::new();
        let path = home_dir().join(".t3/userdata/usage-model-rates.json");
        let Ok(bytes) = fs::read(&path) else {
            return map;
        };
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return map;
        };
        let Some(doc) = val.get("document").and_then(|d| d.as_object()) else {
            return map;
        };
        for (k, v) in doc {
            // Only pick canonical direct keys (no cloud reseller/region prefixes)
            let lk = k.to_ascii_lowercase();
            let norm = if let Some(rest) = lk.strip_prefix("gemini/") {
                rest
            } else if !lk.contains('/') && !lk.contains('.') {
                lk.as_str()
            } else {
                continue;
            };
            let Some(inp) = v.get("input_cost_per_token").and_then(|x| x.as_f64()) else {
                continue;
            };
            let Some(out) = v.get("output_cost_per_token").and_then(|x| x.as_f64()) else {
                continue;
            };
            let cr = v
                .get("cache_read_input_token_cost")
                .and_then(|x| x.as_f64())
                .unwrap_or(inp * 0.1);
            map.insert(
                norm.to_string(),
                ModelRate::flat(inp * 1e6, cr * 1e6, out * 1e6),
            );
        }
        map
    })
}

/// Normalize agy model identifiers by stripping reasoning-effort suffixes.
pub fn normalize_base_model(model: &str) -> String {
    let mut s = model.trim().to_ascii_lowercase();
    for prefix in ["gemini/", "anthropic/", "openai/"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.to_string();
        }
    }
    for suffix in [
        "-xhigh",
        "-high",
        "-medium",
        "-low",
        "-max",
        "-minimal",
        "-thinking",
        "-fast",
    ] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.to_string();
            break;
        }
    }
    s
}

/// Resolve official API rate (USD per 1M tokens) for an `agy` model name.
pub fn lookup_rate(model: &str) -> Option<ModelRate> {
    let lower = model.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "unknown" {
        return None;
    }

    let base = normalize_base_model(&lower);

    // 1. User custom overrides (~/.config/agystat/config.json)
    let overrides = user_overrides();
    if let Some(&r) = overrides.get(&lower).or_else(|| overrides.get(&base)) {
        return Some(r);
    }

    // 2. Built-in official API list rates (USD / 1M tokens)
    if let Some(r) = builtin_rate(&base) {
        return Some(r);
    }

    // 3. Lazy fallback to local t3 usage-model-rates.json if available
    let fb = fallback_t3_rates();
    fb.get(&lower).or_else(|| fb.get(&base)).copied()
}

fn builtin_rate(base: &str) -> Option<ModelRate> {
    match base {
        // Google Gemini 4 family (official API list pricing)
        "gemini-4-carbon" | "gemini-4-argon" => Some(ModelRate::flat(4.0, 0.20, 20.0)),
        "gemini-4-neon" => Some(ModelRate::flat(3.0, 0.15, 15.0)),
        "gemini-4-hydrogen" => Some(ModelRate::flat(1.5, 0.075, 7.5)),
        "gemini-4-live" => Some(ModelRate::flat(0.75, 0.075, 4.5)),

        // Google Gemini 3 family
        "gemini-3.7-flash" => Some(ModelRate::flat(0.75, 0.075, 3.75)),
        "gemini-3.5-flash" => Some(ModelRate::flat(1.5, 0.15, 9.0)),
        "gemini-3.5-flash-lite" => Some(ModelRate::flat(0.3, 0.03, 2.5)),
        "gemini-3.1-pro" | "gemini-3.1-pro-preview" | "gemini-3-pro" | "gemini-3-pro-preview" => {
            Some(ModelRate::flat(2.0, 0.20, 12.0))
        }
        "gemini-3-flash" | "gemini-3-flash-preview" => Some(ModelRate::flat(0.5, 0.05, 3.0)),
        "gemini-3.1-flash-lite" => Some(ModelRate::flat(0.25, 0.025, 1.5)),

        // Google Gemini 2.5 family
        "gemini-2.5-pro" => Some(ModelRate::tiered(1.25, 0.125, 10.0, 200_000, 2.5, 0.25, 15.0)),
        "gemini-2.5-flash" => Some(ModelRate::flat(0.3, 0.03, 2.5)),
        "gemini-2.5-flash-lite" => Some(ModelRate::flat(0.1, 0.01, 0.4)),

        // Anthropic Claude 5.5 / 5 family
        "claude-opus-5-5" | "claude-opus-5.5" => Some(ModelRate::flat(4.0, 0.20, 20.0)),
        "claude-sonnet-5-5" | "claude-sonnet-5.5" => Some(ModelRate::flat(2.0, 0.10, 10.0)),
        "claude-opus-5" => Some(ModelRate::flat(5.0, 0.50, 25.0)),
        "claude-sonnet-5" => Some(ModelRate::flat(2.0, 0.20, 10.0)),

        // Anthropic Claude 4.x family
        "claude-opus-4-8" | "claude-opus-4-7" | "claude-opus-4-6" | "claude-opus-4-5"
        | "claude-opus-4.6" | "claude-opus-4.5" => Some(ModelRate::flat(5.0, 0.50, 25.0)),
        "claude-opus-4-1" | "claude-opus-4" => Some(ModelRate::flat(15.0, 1.50, 75.0)),
        "claude-sonnet-4-6" | "claude-sonnet-4.6" => Some(ModelRate::flat(3.0, 0.30, 15.0)),
        "claude-sonnet-4-5" | "claude-sonnet-4.5" | "claude-sonnet-4" => {
            Some(ModelRate::tiered(3.0, 0.30, 15.0, 200_000, 6.0, 0.60, 22.5))
        }
        "claude-haiku-4-5" | "claude-haiku-4.5" => Some(ModelRate::flat(1.0, 0.10, 5.0)),

        // OpenAI GPT-5 family (in case used via agy 3P)
        "gpt-5.4" => Some(ModelRate::tiered(2.5, 0.25, 15.0, 272_000, 5.0, 0.50, 22.5)),
        "gpt-5.3-codex" | "gpt-5.2" | "gpt-5.2-codex" => Some(ModelRate::flat(1.75, 0.175, 14.0)),
        "gpt-5" | "gpt-5.1" => Some(ModelRate::flat(1.25, 0.125, 10.0)),
        "gpt-5-mini" => Some(ModelRate::flat(0.25, 0.025, 2.0)),

        _ => {
            // Prefix fallback for dated variants like claude-opus-4-5-20251101 or gemini-4-carbon-001
            if base.starts_with("gemini-4-carbon") || base.starts_with("gemini-4-argon") {
                Some(ModelRate::flat(4.0, 0.20, 20.0))
            } else if base.starts_with("gemini-4-neon") {
                Some(ModelRate::flat(3.0, 0.15, 15.0))
            } else if base.starts_with("gemini-4-hydrogen") {
                Some(ModelRate::flat(1.5, 0.075, 7.5))
            } else if base.starts_with("claude-opus-5-5") || base.starts_with("claude-opus-5.5") {
                Some(ModelRate::flat(4.0, 0.20, 20.0))
            } else if base.starts_with("claude-sonnet-5-5")
                || base.starts_with("claude-sonnet-5.5")
            {
                Some(ModelRate::flat(2.0, 0.10, 10.0))
            } else if base.starts_with("claude-opus-5") {
                Some(ModelRate::flat(5.0, 0.50, 25.0))
            } else if base.starts_with("claude-sonnet-5") {
                Some(ModelRate::flat(2.0, 0.20, 10.0))
            } else if base.starts_with("claude-opus-4-6") || base.starts_with("claude-opus-4-5") {
                Some(ModelRate::flat(5.0, 0.50, 25.0))
            } else if base.starts_with("claude-sonnet-4") {
                Some(ModelRate::flat(3.0, 0.30, 15.0))
            } else {
                None
            }
        }
    }
}

pub fn fmt_usd(usd: f64) -> String {
    if usd >= 10_000.0 {
        format!("${:.1}K", usd / 1_000.0)
    } else if usd >= 1_000.0 {
        format!("${:.0}", usd)
    } else if usd >= 100.0 {
        format!("${:.1}", usd)
    } else if usd >= 0.01 || usd == 0.0 {
        format!("${:.2}", usd)
    } else {
        format!("${:.4}", usd)
    }
}

pub fn fmt_usd_compact(usd: f64) -> String {
    if usd >= 10_000.0 {
        format!("${:.1}K", usd / 1_000.0)
    } else if usd >= 1_000.0 {
        format!("${:.2}K", usd / 1_000.0)
    } else if usd >= 100.0 {
        format!("${:.0}", usd)
    } else if usd >= 10.0 {
        format!("${:.1}", usd)
    } else if usd >= 0.1 {
        format!("${:.2}", usd)
    } else if usd > 0.0 {
        format!("${:.3}", usd)
    } else {
        "$0".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lookup_active_models() {
        let carbon = lookup_rate("gemini-4-carbon-high").expect("carbon");
        assert!((carbon.input_per_m - 4.0).abs() < 1e-9);
        assert!((carbon.cache_read_per_m - 0.2).abs() < 1e-9);
        assert!((carbon.output_per_m - 20.0).abs() < 1e-9);

        let neon = lookup_rate("gemini-4-neon-xhigh").expect("neon");
        assert!((neon.input_per_m - 3.0).abs() < 1e-9);

        let opus = lookup_rate("claude-opus-5-5-high").expect("opus 5.5");
        assert!((opus.input_per_m - 4.0).abs() < 1e-9);
        assert!((opus.cache_read_per_m - 0.2).abs() < 1e-9);
        assert!((opus.output_per_m - 20.0).abs() < 1e-9);

        let sonnet = lookup_rate("claude-sonnet-5-5-medium").expect("sonnet 5.5");
        assert!((sonnet.input_per_m - 2.0).abs() < 1e-9);
        assert!((sonnet.cache_read_per_m - 0.1).abs() < 1e-9);
        assert!((sonnet.output_per_m - 10.0).abs() < 1e-9);

        assert!(lookup_rate("unknown").is_none());
    }

    #[test]
    fn test_calc_cost() {
        let carbon = lookup_rate("gemini-4-carbon-high").unwrap();
        let (in_u, cr_u, out_u, saved) = carbon.calc_cost(1_000_000, 10_000_000, 500_000);
        assert!((in_u - 4.0).abs() < 1e-9);
        assert!((cr_u - 2.0).abs() < 1e-9);
        assert!((out_u - 10.0).abs() < 1e-9);
        assert!((saved - 38.0).abs() < 1e-9);
    }
}
