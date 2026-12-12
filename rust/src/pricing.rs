//! API cost pricing catalog (USD per 1M tokens) with optional local `pricing.json` overrides
//! and offline LiteLLM `model_prices_and_context_window.json` import.
//!
//! Safety guarantee:
//!   - Strictly zero network requests: never downloads price tables online.
//!   - Never touches `~/.gemini/antigravity-cli`, `~/.claude`, `~/.codex`, or `~/.grok`.
//!   - Reads optional `pricing.json` and offline `model_prices_and_context_window.json` next to
//!     the executable (or `--pricing` / `--litellm-pricing`), hot-reloading on `(mtime, size)`.
//!   - Only writes to that local `pricing.json` when the user explicitly saves or resets a custom
//!     model price inside the dashboard Pricing editor.

use chrono::NaiveDate;
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Cost calculation strategy (`ccusage`-compatible semantics):
///   - `Auto` (default): prefer native log `costUSD` / `cost_usd` when present; fall back to local catalog.
///   - `Calculate`: always recalculate from local pricing catalog (ignoring native log cost fields).
///   - `Display`: display only native log `costUSD` / `cost_usd`; turns without native cost are marked unpriced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CostCalcMode {
    #[default]
    Auto,
    Calculate,
    Display,
}

impl CostCalcMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "calculate" | "calc" => Some(Self::Calculate),
            "display" | "native" => Some(Self::Display),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Calculate => "calculate",
            Self::Display => "display",
        }
    }

    pub fn label_cn(self) -> &'static str {
        match self {
            Self::Auto => "自动(原生优先)",
            Self::Calculate => "本地重算",
            Self::Display => "仅原生费用",
        }
    }
}

/// USD price per 1,000,000 tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ModelRate {
    pub input: f64,       // Uncached input ($ / 1M)
    pub cache_read: f64,  // Prompt cache hit ($ / 1M)
    pub cache_write: f64, // Prompt cache creation ($ / 1M)
    pub output: f64,      // Output including thinking ($ / 1M)
}

impl ModelRate {
    pub const fn new(input: f64, cache_read: f64, cache_write: f64, output: f64) -> Self {
        Self {
            input,
            cache_read,
            cache_write,
            output,
        }
    }

    pub fn calculate(self, input: u64, cache_read: u64, cache_write: u64, output: u64) -> CostBreakdown {
        const PER_M: f64 = 1_000_000.0;
        let input_usd = (input as f64 / PER_M) * self.input;
        let cache_read_usd = (cache_read as f64 / PER_M) * self.cache_read;
        let cache_write_usd = (cache_write as f64 / PER_M) * self.cache_write;
        let output_usd = (output as f64 / PER_M) * self.output;
        let cache_saved_usd = if self.input > self.cache_read {
            (cache_read as f64 / PER_M) * (self.input - self.cache_read)
        } else {
            0.0
        };
        if ![input_usd, cache_read_usd, cache_write_usd, output_usd, cache_saved_usd].iter().all(|x| x.is_finite()) {
            return CostBreakdown::unpriced();
        }
        CostBreakdown {
            input_usd,
            cache_read_usd,
            cache_write_usd,
            output_usd,
            cache_saved_usd,
            unpriced_calls: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CostBreakdown {
    pub input_usd: f64,
    pub cache_read_usd: f64,
    pub cache_write_usd: f64,
    pub output_usd: f64,
    pub cache_saved_usd: f64,
    pub unpriced_calls: u64,
}

impl CostBreakdown {
    pub fn unpriced() -> Self {
        Self {
            unpriced_calls: 1,
            ..Default::default()
        }
    }

    pub fn total_usd(&self) -> f64 {
        self.input_usd + self.cache_read_usd + self.cache_write_usd + self.output_usd
    }

    pub fn non_cached_usd(&self) -> f64 {
        self.input_usd + self.cache_write_usd + self.output_usd
    }

    pub fn input_plus_write_usd(&self) -> f64 {
        self.input_usd + self.cache_write_usd
    }

    pub fn merge(&mut self, other: &CostBreakdown) {
        self.input_usd += other.input_usd;
        self.cache_read_usd += other.cache_read_usd;
        self.cache_write_usd += other.cache_write_usd;
        self.output_usd += other.output_usd;
        self.cache_saved_usd += other.cache_saved_usd;
        self.unpriced_calls = self.unpriced_calls.saturating_add(other.unpriced_calls);
    }

    pub fn has_unpriced(&self) -> bool {
        self.unpriced_calls > 0
    }

    pub fn is_fully_unpriced(&self, calls: u64) -> bool {
        calls > 0 && self.unpriced_calls >= calls
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceSource {
    CustomExact,
    CustomPrefix,
    LiteLlmExact,
    LiteLlmPrefix,
    Builtin,
    Unpriced,
}

impl PriceSource {
    pub fn label_cn(self) -> &'static str {
        match self {
            PriceSource::CustomExact => "自定义(精确)",
            PriceSource::CustomPrefix => "自定义(前缀)",
            PriceSource::LiteLlmExact => "LiteLLM(精确)",
            PriceSource::LiteLlmPrefix => "LiteLLM(前缀)",
            PriceSource::Builtin => "内置默认",
            PriceSource::Unpriced => "未定价",
        }
    }

    pub fn is_custom(self) -> bool {
        matches!(self, PriceSource::CustomExact | PriceSource::CustomPrefix)
    }

    pub fn is_litellm(self) -> bool {
        matches!(self, PriceSource::LiteLlmExact | PriceSource::LiteLlmPrefix)
    }
}

#[derive(Debug, Clone)]
pub struct PricingTableRow {
    pub model: String,
    pub source: PriceSource,
    pub matched_rule: String,
    pub rate: Option<ModelRate>,
    pub is_reference: bool, // false = observed in logs or custom rule; true = unused built-in reference
    pub custom_key: Option<String>,
    pub note: String,
}

struct BuiltinSpec {
    display: &'static str,
    prefixes: &'static [&'static str],
    base: ModelRate,
    long_threshold: Option<u64>,
    long_rate: Option<ModelRate>,
    intro_before: Option<(i32, u32, u32)>,
    intro_rate: Option<ModelRate>,
    note: &'static str,
}

impl BuiltinSpec {
    fn resolve(&self, ctx: u64, date: Option<NaiveDate>) -> ModelRate {
        if let (Some((y, m, d)), Some(ir)) = (self.intro_before, self.intro_rate) {
            if let Some(cutoff) = NaiveDate::from_ymd_opt(y, m, d) {
                if date.map(|dt| dt < cutoff).unwrap_or(false) {
                    return ir;
                }
            }
        }
        if let (Some(th), Some(lr)) = (self.long_threshold, self.long_rate) {
            if ctx > th {
                return lr;
            }
        }
        self.base
    }
}

const BUILTIN_SPECS: &[BuiltinSpec] = &[
    // --- Google Gemini 4 family ---
    BuiltinSpec {
        display: "gemini-4-neon",
        prefixes: &["gemini-4-neon"],
        base: ModelRate::new(3.00, 0.15, 3.00, 15.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "1M 统一价",
    },
    BuiltinSpec {
        display: "gemini-4-hydrogen",
        prefixes: &["gemini-4-hydrogen"],
        base: ModelRate::new(1.50, 0.075, 1.50, 7.50),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gemini-4-carbon",
        prefixes: &["gemini-4-carbon", "gemini-4-argon"],
        base: ModelRate::new(4.00, 0.20, 4.00, 20.00),
        long_threshold: None,
        long_rate: None,
        intro_before: Some((2026, 12, 1)),
        intro_rate: Some(ModelRate::new(2.00, 0.10, 2.00, 10.00)),
        note: "12/1前推广价 $2/$10",
    },
    // --- Google Gemini 3 / 2.5 family (most-specific prefixes first) ---
    BuiltinSpec {
        display: "gemini-3.8-flash",
        prefixes: &["gemini-3-8-flash", "gemini-3-6-flash"],
        base: ModelRate::new(1.50, 0.15, 1.50, 7.50),
        long_threshold: None,
        long_rate: None,
        intro_before: Some((2027, 1, 1)),
        intro_rate: Some(ModelRate::new(0.75, 0.075, 0.75, 3.75)),
        note: "2026推广价 $0.75/$3.75",
    },
    BuiltinSpec {
        display: "gemini-3.5-flash-lite",
        prefixes: &["gemini-3-5-flash-lite"],
        base: ModelRate::new(0.30, 0.03, 0.30, 2.50),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gemini-3.1-flash-lite",
        prefixes: &["gemini-3-1-flash-lite"],
        base: ModelRate::new(0.25, 0.025, 0.25, 1.50),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gemini-3.1-pro",
        prefixes: &["gemini-3-1-pro", "gemini-3-0-pro", "gemini-3-pro"],
        base: ModelRate::new(2.00, 0.20, 2.00, 12.00),
        long_threshold: Some(200_000),
        long_rate: Some(ModelRate::new(4.00, 0.40, 4.00, 18.00)),
        intro_before: None,
        intro_rate: None,
        note: ">200K 阶梯 $4/$18",
    },
    BuiltinSpec {
        display: "gemini-3-flash",
        prefixes: &["gemini-3-flash", "gemini-3-0-flash"],
        base: ModelRate::new(0.50, 0.05, 0.50, 3.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gemini-2.5-pro",
        prefixes: &["gemini-2-5-pro"],
        base: ModelRate::new(1.25, 0.125, 1.25, 10.00),
        long_threshold: Some(200_000),
        long_rate: Some(ModelRate::new(2.50, 0.25, 2.50, 15.00)),
        intro_before: None,
        intro_rate: None,
        note: ">200K 阶梯 $2.5/$15",
    },
    BuiltinSpec {
        display: "gemini-2.5-flash-lite",
        prefixes: &["gemini-2-5-flash-lite"],
        base: ModelRate::new(0.10, 0.025, 0.10, 0.40),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gemini-2.5-flash",
        prefixes: &["gemini-2-5-flash"],
        base: ModelRate::new(0.30, 0.03, 0.30, 2.50),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gemini-2.0-flash-lite",
        prefixes: &["gemini-2-0-flash-lite"],
        base: ModelRate::new(0.075, 0.01875, 0.075, 0.30),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gemini-2.0-flash",
        prefixes: &["gemini-2-0-flash"],
        base: ModelRate::new(0.10, 0.025, 0.10, 0.40),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    // --- Anthropic Claude family ---
    BuiltinSpec {
        display: "claude-opus-5-5",
        prefixes: &["claude-opus-5-5"],
        base: ModelRate::new(4.00, 0.20, 5.00, 20.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "1M 统一价",
    },
    BuiltinSpec {
        display: "claude-sonnet-5-5",
        prefixes: &["claude-sonnet-5-5"],
        base: ModelRate::new(2.00, 0.10, 2.50, 10.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "claude-haiku-5-5",
        prefixes: &["claude-haiku-5-5"],
        base: ModelRate::new(0.10, 0.01, 0.125, 0.50),
        long_threshold: Some(100_000),
        long_rate: Some(ModelRate::new(0.50, 0.05, 0.625, 2.50)),
        intro_before: None,
        intro_rate: None,
        note: ">100K 阶梯 $0.5/$2.5",
    },
    BuiltinSpec {
        display: "claude-fable-5-2",
        prefixes: &["claude-fable-5-2", "claude-mythos-5-2"],
        base: ModelRate::new(8.00, 0.20, 10.00, 40.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "1M 统一价",
    },
    BuiltinSpec {
        display: "claude-fable-5-1",
        prefixes: &["claude-fable-5-1", "claude-mythos-5-1"],
        base: ModelRate::new(10.00, 0.25, 12.50, 50.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "1M 统一价",
    },
    BuiltinSpec {
        display: "claude-opus-5",
        prefixes: &["claude-opus-5"],
        base: ModelRate::new(5.00, 0.50, 6.25, 25.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "claude-sonnet-5",
        prefixes: &["claude-sonnet-5"],
        base: ModelRate::new(2.00, 0.20, 2.50, 10.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "claude-opus-4-7",
        prefixes: &["claude-opus-4-7"],
        base: ModelRate::new(5.00, 0.50, 6.25, 25.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "1M 统一价",
    },
    BuiltinSpec {
        display: "claude-opus-4-6",
        prefixes: &["claude-opus-4-6", "claude-opus-4-5"],
        base: ModelRate::new(5.00, 0.50, 6.25, 25.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "claude-opus-4",
        prefixes: &["claude-opus-4"],
        base: ModelRate::new(15.00, 1.50, 18.75, 75.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "claude-sonnet-4",
        prefixes: &["claude-sonnet-4", "claude-3-7-sonnet", "claude-3-5-sonnet"],
        base: ModelRate::new(3.00, 0.30, 3.75, 15.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "claude-haiku-4-5",
        prefixes: &["claude-haiku-4-5"],
        base: ModelRate::new(1.00, 0.10, 1.25, 5.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "claude-3-5-haiku",
        prefixes: &["claude-3-5-haiku"],
        base: ModelRate::new(0.80, 0.08, 1.00, 4.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    // --- OpenAI GPT-6 / GPT-5 / Codex / o-series (most-specific prefixes before shorter ones like "gpt-5") ---
    BuiltinSpec {
        display: "gpt-6.3-astra",
        prefixes: &["gpt-6-3-astra", "gpt-6-2-astra"],
        base: ModelRate::new(8.00, 0.40, 10.00, 40.00),
        long_threshold: Some(272_000),
        long_rate: Some(ModelRate::new(16.00, 0.80, 20.00, 60.00)),
        intro_before: None,
        intro_rate: None,
        note: ">272K $16/$60",
    },
    BuiltinSpec {
        display: "gpt-6-astra",
        prefixes: &["gpt-6-astra"],
        base: ModelRate::new(10.00, 1.00, 10.00, 50.00),
        long_threshold: Some(272_000),
        long_rate: Some(ModelRate::new(20.00, 2.00, 20.00, 75.00)),
        intro_before: None,
        intro_rate: None,
        note: ">272K $20/$75",
    },
    BuiltinSpec {
        display: "gpt-6.2-sol",
        prefixes: &["gpt-6-2-sol", "gpt-6-1-sol", "gpt-6-sol"],
        base: ModelRate::new(2.00, 0.10, 2.50, 10.00),
        long_threshold: Some(272_000),
        long_rate: Some(ModelRate::new(4.00, 0.20, 5.00, 15.00)),
        intro_before: None,
        intro_rate: None,
        note: ">272K $4/$15",
    },
    BuiltinSpec {
        display: "gpt-6.1-terra",
        prefixes: &["gpt-6-1-terra", "gpt-6-terra"],
        base: ModelRate::new(1.00, 0.05, 1.25, 5.00),
        long_threshold: Some(272_000),
        long_rate: Some(ModelRate::new(2.00, 0.10, 2.50, 7.50)),
        intro_before: None,
        intro_rate: None,
        note: ">272K $2/$7.5",
    },
    BuiltinSpec {
        display: "gpt-6-luna",
        prefixes: &["gpt-6-2-luna", "gpt-6-1-luna", "gpt-6-luna"],
        base: ModelRate::new(0.10, 0.01, 0.125, 0.50),
        long_threshold: Some(272_000),
        long_rate: Some(ModelRate::new(0.20, 0.02, 0.25, 0.75)),
        intro_before: None,
        intro_rate: None,
        note: ">272K $0.2/$0.75",
    },
    BuiltinSpec {
        display: "gpt-5.6-sol",
        prefixes: &["gpt-5-6-sol"],
        base: ModelRate::new(4.00, 0.40, 5.00, 20.00),
        long_threshold: Some(272_000),
        long_rate: Some(ModelRate::new(8.00, 0.80, 10.00, 30.00)),
        intro_before: None,
        intro_rate: None,
        note: ">272K $8/$30",
    },
    BuiltinSpec {
        display: "gpt-5.6-terra",
        prefixes: &["gpt-5-6-terra"],
        base: ModelRate::new(2.00, 0.20, 2.00, 12.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5.6-luna",
        prefixes: &["gpt-5-6-luna"],
        base: ModelRate::new(0.20, 0.02, 0.20, 1.20),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5.5-pro",
        prefixes: &["gpt-5-5-pro"],
        base: ModelRate::new(30.00, 30.00, 30.00, 180.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "无缓存折扣",
    },
    BuiltinSpec {
        display: "gpt-5.5",
        prefixes: &["gpt-5-5"],
        base: ModelRate::new(5.00, 0.50, 5.00, 30.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5.4-pro",
        prefixes: &["gpt-5-4-pro"],
        base: ModelRate::new(30.00, 30.00, 30.00, 180.00),
        long_threshold: Some(272_000),
        long_rate: Some(ModelRate::new(60.00, 60.00, 60.00, 270.00)),
        intro_before: None,
        intro_rate: None,
        note: ">272K $60/$270",
    },
    BuiltinSpec {
        display: "gpt-5.4-mini",
        prefixes: &["gpt-5-4-mini"],
        base: ModelRate::new(0.75, 0.075, 0.75, 4.50),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5.4-nano",
        prefixes: &["gpt-5-4-nano"],
        base: ModelRate::new(0.20, 0.02, 0.20, 1.25),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5.4",
        prefixes: &["gpt-5-4"],
        base: ModelRate::new(2.50, 0.25, 2.50, 15.00),
        long_threshold: Some(272_000),
        long_rate: Some(ModelRate::new(5.00, 0.50, 5.00, 22.50)),
        intro_before: None,
        intro_rate: None,
        note: ">272K $5/$22.5",
    },
    BuiltinSpec {
        display: "gpt-5.3-codex",
        prefixes: &["gpt-5-3-codex"],
        base: ModelRate::new(1.75, 0.175, 1.75, 14.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5.2-codex",
        prefixes: &["gpt-5-2-codex"],
        base: ModelRate::new(1.75, 0.175, 1.75, 14.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5.2",
        prefixes: &["gpt-5-2"],
        base: ModelRate::new(1.75, 0.175, 1.75, 14.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5.1-codex-mini",
        prefixes: &["gpt-5-1-codex-mini"],
        base: ModelRate::new(0.25, 0.025, 0.25, 2.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5.1-codex",
        prefixes: &["gpt-5-1-codex"],
        base: ModelRate::new(1.25, 0.125, 1.25, 10.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5.1",
        prefixes: &["gpt-5-1"],
        base: ModelRate::new(1.25, 0.125, 1.25, 10.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5-codex",
        prefixes: &["gpt-5-codex"],
        base: ModelRate::new(1.25, 0.125, 1.25, 10.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5-mini",
        prefixes: &["gpt-5-mini"],
        base: ModelRate::new(0.25, 0.025, 0.25, 2.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5-nano",
        prefixes: &["gpt-5-nano"],
        base: ModelRate::new(0.05, 0.005, 0.05, 0.40),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-5",
        prefixes: &["gpt-5"],
        base: ModelRate::new(1.25, 0.125, 1.25, 10.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "codex-mini-latest",
        prefixes: &["codex-mini-latest", "codex-mini"],
        base: ModelRate::new(1.50, 0.375, 1.50, 6.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-4.1-mini",
        prefixes: &["gpt-4-1-mini"],
        base: ModelRate::new(0.40, 0.10, 0.40, 1.60),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-4.1-nano",
        prefixes: &["gpt-4-1-nano"],
        base: ModelRate::new(0.10, 0.025, 0.10, 0.40),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-4.1",
        prefixes: &["gpt-4-1"],
        base: ModelRate::new(2.00, 0.50, 2.00, 8.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-4o-mini",
        prefixes: &["gpt-4o-mini"],
        base: ModelRate::new(0.15, 0.075, 0.15, 0.60),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "gpt-4o",
        prefixes: &["gpt-4o"],
        base: ModelRate::new(2.50, 1.25, 2.50, 10.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "o3-mini",
        prefixes: &["o3-mini", "o4-mini"],
        base: ModelRate::new(1.10, 0.55, 1.10, 4.40),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "o3",
        prefixes: &["o3"],
        base: ModelRate::new(2.00, 0.50, 2.00, 8.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    // --- xAI Grok family (most-specific prefixes first) ---
    BuiltinSpec {
        display: "grok-4.7-build-fast",
        prefixes: &["grok-4-7-build-fast", "grok-4-7-fast"],
        base: ModelRate::new(1.36, 0.34, 1.36, 4.08),
        long_threshold: Some(200_000),
        long_rate: Some(ModelRate::new(2.04, 0.51, 2.04, 6.12)),
        intro_before: None,
        intro_rate: None,
        note: ">200K 1.5x",
    },
    BuiltinSpec {
        display: "grok-4.7",
        prefixes: &["grok-4-7"],
        base: ModelRate::new(2.00, 0.50, 2.00, 6.00),
        long_threshold: Some(200_000),
        long_rate: Some(ModelRate::new(4.00, 1.00, 4.00, 12.00)),
        intro_before: None,
        intro_rate: None,
        note: ">200K 2x",
    },
    BuiltinSpec {
        display: "grok-4.3",
        prefixes: &["grok-4-3", "grok-4-20"],
        base: ModelRate::new(1.25, 0.20, 1.25, 2.50),
        long_threshold: Some(200_000),
        long_rate: Some(ModelRate::new(2.50, 0.40, 2.50, 5.00)),
        intro_before: None,
        intro_rate: None,
        note: ">200K 2x",
    },
    BuiltinSpec {
        display: "grok-4.1-fast",
        prefixes: &["grok-4-1-fast", "grok-4-fast"],
        base: ModelRate::new(0.20, 0.02, 0.20, 0.50),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "grok-4",
        prefixes: &["grok-4-6", "grok-4-5", "grok-4"],
        base: ModelRate::new(3.00, 0.75, 3.00, 15.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "grok-build-0.1",
        prefixes: &["grok-build"],
        base: ModelRate::new(1.00, 0.20, 1.00, 2.00),
        long_threshold: Some(200_000),
        long_rate: Some(ModelRate::new(2.00, 0.40, 2.00, 4.00)),
        intro_before: None,
        intro_rate: None,
        note: ">200K 2x",
    },
    BuiltinSpec {
        display: "grok-code-fast-1",
        prefixes: &["grok-code-fast"],
        base: ModelRate::new(0.20, 0.02, 0.20, 1.50),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    // --- DeepSeek family (most-specific prefixes first) ---
    BuiltinSpec {
        display: "deepseek-v4-pro",
        prefixes: &["deepseek-v4-pro"],
        base: ModelRate::new(0.66, 0.022, 0.66, 1.98),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "离峰价 · 峰时 2x",
    },
    BuiltinSpec {
        display: "deepseek-flash",
        prefixes: &["deepseek-flash", "deepseek-v4-1-flash", "deepseek-v4-flash"],
        base: ModelRate::new(0.15, 0.003, 0.15, 0.60),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "离峰价 · 峰时 2x",
    },
    BuiltinSpec {
        display: "deepseek-reasoner",
        prefixes: &["deepseek-reasoner", "deepseek-r1"],
        base: ModelRate::new(0.55, 0.14, 0.55, 2.19),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "deepseek-chat",
        prefixes: &["deepseek-chat", "deepseek-v3"],
        base: ModelRate::new(0.28, 0.028, 0.28, 0.42),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    // --- Alibaba Qwen family (most-specific prefixes first) ---
    BuiltinSpec {
        display: "qwen4-max",
        prefixes: &["qwen4-max"],
        base: ModelRate::new(1.50, 0.075, 1.50, 4.50),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "1M 统一价",
    },
    BuiltinSpec {
        display: "qwen4-plus",
        prefixes: &["qwen4-plus", "qwen3-7-plus"],
        base: ModelRate::new(0.40, 0.04, 0.40, 1.60),
        long_threshold: Some(256_000),
        long_rate: Some(ModelRate::new(0.50, 0.05, 0.50, 2.00)),
        intro_before: None,
        intro_rate: None,
        note: ">256K 阶梯",
    },
    BuiltinSpec {
        display: "qwen3.5-plus",
        prefixes: &["qwen3-6-plus", "qwen3-5-plus"],
        base: ModelRate::new(0.40, 0.04, 0.40, 2.40),
        long_threshold: Some(256_000),
        long_rate: Some(ModelRate::new(0.50, 0.05, 0.50, 3.00)),
        intro_before: None,
        intro_rate: None,
        note: ">256K $0.5/$3",
    },
    BuiltinSpec {
        display: "qwen3-coder-next",
        prefixes: &["qwen3-coder-next"],
        base: ModelRate::new(0.50, 0.05, 0.50, 1.20),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "qwen3-coder-flash",
        prefixes: &["qwen3-coder-flash"],
        base: ModelRate::new(0.30, 0.03, 0.30, 1.50),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "qwen3-coder",
        prefixes: &["qwen3-coder"],
        base: ModelRate::new(0.30, 0.03, 0.30, 1.20),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "qwen3-max",
        prefixes: &["qwen3-8-max", "qwen3-max", "qwen-max"],
        base: ModelRate::new(2.00, 0.25, 2.00, 6.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "qwen-plus",
        prefixes: &["qwen3-8-flash", "qwen3-flash", "qwen-plus", "qwen-turbo", "qwen-flash"],
        base: ModelRate::new(0.15, 0.016, 0.15, 0.47),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    // --- Zhipu / Z.AI GLM family (most-specific prefixes first) ---
    BuiltinSpec {
        display: "glm-5.3-flashx",
        prefixes: &["glm-5-3-flashx"],
        base: ModelRate::new(0.37, 0.075, 0.37, 1.25),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "glm-5.3-flash",
        prefixes: &["glm-5-3-flash"],
        base: ModelRate::new(0.15, 0.03, 0.15, 0.50),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "glm-5.4",
        prefixes: &["glm-5-4", "glm-5-3", "glm-5-2", "glm-5-1"],
        base: ModelRate::new(1.40, 0.26, 1.40, 4.40),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "glm-5-turbo",
        prefixes: &["glm-5-turbo"],
        base: ModelRate::new(1.20, 0.24, 1.20, 4.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "glm-5",
        prefixes: &["glm-5"],
        base: ModelRate::new(1.00, 0.20, 1.00, 3.20),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "glm-4.7-flashx",
        prefixes: &["glm-4-7-flashx", "glm-4-7-flash"],
        base: ModelRate::new(0.07, 0.01, 0.07, 0.40),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "glm-4.5-air",
        prefixes: &["glm-4-5-air", "glm-4-air"],
        base: ModelRate::new(0.20, 0.03, 0.20, 1.10),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "glm-4.7",
        prefixes: &["glm-4-7", "glm-4-6", "glm-4-5"],
        base: ModelRate::new(0.60, 0.11, 0.60, 2.20),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    // --- Moonshot Kimi family (most-specific prefixes first) ---
    BuiltinSpec {
        display: "kimi-k3.1-pro",
        prefixes: &["kimi-k3-1-pro", "kimi-k3-1"],
        base: ModelRate::new(2.00, 0.20, 2.00, 10.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "1M 统一价",
    },
    BuiltinSpec {
        display: "kimi-k3",
        prefixes: &["kimi-k3"],
        base: ModelRate::new(3.00, 0.30, 3.00, 15.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "kimi-k2.7-code",
        prefixes: &["kimi-k2-7-code", "kimi-k2-6", "kimi-k2-5", "kimi-k2-code"],
        base: ModelRate::new(0.95, 0.19, 0.95, 4.00),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "kimi-k2",
        prefixes: &["kimi-k2"],
        base: ModelRate::new(0.60, 0.15, 0.60, 2.50),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    // --- MiniMax family (most-specific prefixes first) ---
    BuiltinSpec {
        display: "minimax-m4",
        prefixes: &["minimax-m4"],
        base: ModelRate::new(0.80, 0.05, 0.80, 3.10),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "1M 统一价",
    },
    BuiltinSpec {
        display: "minimax-m3.1-flash",
        prefixes: &["minimax-m3-1-flash"],
        base: ModelRate::new(0.15, 0.015, 0.15, 0.60),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "minimax-m3",
        prefixes: &["minimax-m3"],
        base: ModelRate::new(0.30, 0.06, 0.30, 1.20),
        long_threshold: Some(512_000),
        long_rate: Some(ModelRate::new(0.60, 0.12, 0.60, 2.40)),
        intro_before: None,
        intro_rate: None,
        note: ">512K 2x",
    },
    BuiltinSpec {
        display: "minimax-m2.7",
        prefixes: &["minimax-m2-7"],
        base: ModelRate::new(0.60, 0.06, 0.60, 1.80),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "minimax-m2.5",
        prefixes: &["minimax-m2-5", "minimax-m2-1", "minimax-m2"],
        base: ModelRate::new(0.30, 0.03, 0.30, 1.20),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    // --- ByteDance Doubao Seed family (most-specific prefixes first) ---
    BuiltinSpec {
        display: "doubao-seed-2.0-pro",
        prefixes: &["doubao-seed-2-0-pro", "doubao-seed-2-0-code", "doubao-seed-code"],
        base: ModelRate::new(0.45, 0.09, 0.45, 2.25),
        long_threshold: Some(32_000),
        long_rate: Some(ModelRate::new(0.67, 0.135, 0.67, 3.36)),
        intro_before: None,
        intro_rate: None,
        note: ">32K 阶梯",
    },
    BuiltinSpec {
        display: "doubao-seed-2.0-lite",
        prefixes: &["doubao-seed-2-0-lite", "doubao-seed-lite"],
        base: ModelRate::new(0.09, 0.018, 0.09, 0.54),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
    BuiltinSpec {
        display: "doubao-seed-2.0-mini",
        prefixes: &["doubao-seed-2-0-mini", "doubao-seed-mini"],
        base: ModelRate::new(0.03, 0.006, 0.03, 0.29),
        long_threshold: None,
        long_rate: None,
        intro_before: None,
        intro_rate: None,
        note: "",
    },
];

#[derive(Debug, Clone)]
struct CustomRateRule {
    raw_key: String,   // Original user key as written in pricing.json
    exact_key: String, // Lowercase trimmed key preserving effort suffix (for exact match)
    prefix: String,    // Normalized key stripping effort suffix (for prefix/family match)
    has_effort_suffix: bool,
    base: ModelRate,
    long_threshold: Option<u64>,
    long_rate: Option<ModelRate>,
}

impl CustomRateRule {
    fn resolve(&self, total_input_tokens: u64) -> ModelRate {
        if let (Some(th), Some(lr)) = (self.long_threshold, self.long_rate) {
            if total_input_tokens > th {
                return lr;
            }
        }
        self.base
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSig {
    mtime_secs: u64,
    mtime_nanos: u32,
    len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedRule {
    CustomExact(usize),
    CustomPrefix(usize),
    LiteLlmExact(usize),
    LiteLlmPrefix(usize),
    Builtin(usize),
    Unpriced,
}

const RATE_CACHE_MAX: usize = 512;

#[derive(Debug)]
pub struct PricingCatalog {
    override_path: Option<PathBuf>,
    override_sig: Option<FileSig>,
    custom_rules: Vec<CustomRateRule>,
    litellm_path: Option<PathBuf>,
    litellm_sig: Option<FileSig>,
    litellm_rules: Vec<CustomRateRule>,
    rate_cache: RefCell<HashMap<String, ResolvedRule>>,
}

impl Clone for PricingCatalog {
    fn clone(&self) -> Self {
        Self {
            override_path: self.override_path.clone(),
            override_sig: self.override_sig,
            custom_rules: self.custom_rules.clone(),
            litellm_path: self.litellm_path.clone(),
            litellm_sig: self.litellm_sig,
            litellm_rules: self.litellm_rules.clone(),
            rate_cache: RefCell::new(HashMap::new()),
        }
    }
}

impl Default for PricingCatalog {
    fn default() -> Self {
        Self::new(Self::default_override_path()).with_litellm_path(Self::default_litellm_path())
    }
}

impl PricingCatalog {
    pub fn new(override_path: Option<PathBuf>) -> Self {
        let mut cat = Self {
            override_path,
            override_sig: None,
            custom_rules: Vec::new(),
            litellm_path: None,
            litellm_sig: None,
            litellm_rules: Vec::new(),
            rate_cache: RefCell::new(HashMap::new()),
        };
        cat.refresh();
        cat
    }

    /// Attaches an optional offline LiteLLM `model_prices_and_context_window.json` file.
    /// Priority order: custom `pricing.json` > offline LiteLLM > built-in defaults.
    pub fn with_litellm_path(mut self, path: Option<PathBuf>) -> Self {
        self.set_litellm_path(path);
        self
    }

    pub fn set_litellm_path(&mut self, path: Option<PathBuf>) {
        self.litellm_path = path;
        self.litellm_sig = None;
        self.litellm_rules.clear();
        self.rate_cache.borrow_mut().clear();
        self.refresh();
    }

    pub fn default_override_path() -> Option<PathBuf> {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                return Some(dir.join("pricing.json"));
            }
        }
        None
    }

    pub fn default_litellm_path() -> Option<PathBuf> {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                return Some(dir.join("model_prices_and_context_window.json"));
            }
        }
        None
    }

    pub fn override_path(&self) -> Option<&Path> {
        self.override_path.as_deref()
    }

    pub fn litellm_path(&self) -> Option<&Path> {
        self.litellm_path.as_deref()
    }

    pub fn custom_rules_count(&self) -> usize {
        self.custom_rules.len()
    }

    pub fn litellm_rules_count(&self) -> usize {
        self.litellm_rules.len()
    }

    /// Re-checks `pricing.json` and offline `model_prices_and_context_window.json` mtime/size
    /// and reloads strictly read-only if changed. Returns `true` if effective pricing rules changed.
    pub fn refresh(&mut self) -> bool {
        let mut changed = false;

        if let Some(path) = self.override_path.clone() {
            let sig = regular_file_sig(&path);
            if sig != self.override_sig {
                self.override_sig = sig;
                match sig {
                    None => {
                        if !self.custom_rules.is_empty() {
                            self.custom_rules.clear();
                            changed = true;
                        }
                    }
                    Some(_) => {
                        self.custom_rules = load_custom_rules(&path);
                        changed = true;
                    }
                }
            }
        }

        if let Some(path) = self.litellm_path.clone() {
            let sig = regular_file_sig(&path);
            if sig != self.litellm_sig {
                self.litellm_sig = sig;
                match sig {
                    None => {
                        if !self.litellm_rules.is_empty() {
                            self.litellm_rules.clear();
                            changed = true;
                        }
                    }
                    Some(_) => {
                        self.litellm_rules = load_litellm_rules(&path);
                        changed = true;
                    }
                }
            }
        }

        if changed {
            self.rate_cache.borrow_mut().clear();
        }
        changed
    }

    /// Saves or updates a custom model price rule in the local `pricing.json` file.
    pub fn upsert_custom_rule(&mut self, raw_model: &str, rate: ModelRate) -> Result<(), String> {
        let key = raw_model.trim();
        if key.is_empty() {
            return Err("模型名不能为空".to_string());
        }
        if !rate.input.is_finite()
            || !rate.cache_read.is_finite()
            || !rate.cache_write.is_finite()
            || !rate.output.is_finite()
            || rate.input < 0.0
            || rate.cache_read < 0.0
            || rate.cache_write < 0.0
            || rate.output < 0.0
        {
            return Err("单价必须为非负数字".to_string());
        }
        let path = self
            .override_path
            .clone()
            .ok_or_else(|| "未配置 pricing.json 路径".to_string())?;

        let (mut root, mut models_map) = load_pricing_json_object(&path);

        // Preserve any existing extra keys (such as long_context) on the matched entry if present.
        let existing_key = models_map
            .keys()
            .find(|k| k.eq_ignore_ascii_case(key))
            .cloned();
        let mut entry = existing_key
            .as_deref()
            .and_then(|k| models_map.remove(k))
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();

        entry.insert("input".to_string(), json!(round_rate(rate.input)));
        entry.insert("cache_read".to_string(), json!(round_rate(rate.cache_read)));
        entry.insert("cache_write".to_string(), json!(round_rate(rate.cache_write)));
        entry.insert("output".to_string(), json!(round_rate(rate.output)));
        models_map.insert(key.to_string(), Value::Object(entry));

        root.insert("models".to_string(), Value::Object(models_map));
        write_pricing_json_object(&path, &root)?;
        self.override_sig = None;
        self.refresh();
        Ok(())
    }

    /// Removes a custom model price rule from local `pricing.json` so it reverts to built-in/unpriced.
    pub fn remove_custom_rule(&mut self, raw_model: &str) -> Result<bool, String> {
        let key = raw_model.trim();
        if key.is_empty() {
            return Ok(false);
        }
        let path = self
            .override_path
            .clone()
            .ok_or_else(|| "未配置 pricing.json 路径".to_string())?;
        if regular_file_sig(&path).is_none() {
            return Ok(false);
        }
        let (mut root, mut models_map) = load_pricing_json_object(&path);
        let exact_target = canonical_exact_key(key);
        let norm_target = normalize_model_key(key);

        let remove_key = models_map
            .keys()
            .find(|k| canonical_exact_key(k) == exact_target)
            .or_else(|| models_map.keys().find(|k| normalize_model_key(k) == norm_target))
            .cloned();

        let Some(k) = remove_key else {
            return Ok(false);
        };
        models_map.remove(&k);
        root.insert("models".to_string(), Value::Object(models_map));
        write_pricing_json_object(&path, &root)?;
        self.override_sig = None;
        self.refresh();
        Ok(true)
    }

    fn resolve_target(&self, model: &str) -> ResolvedRule {
        if let Some(&hit) = self.rate_cache.borrow().get(model) {
            return hit;
        }
        let target = self.resolve_target_uncached(model);
        let mut cache = self.rate_cache.borrow_mut();
        if cache.len() < RATE_CACHE_MAX {
            cache.insert(model.to_string(), target);
        }
        target
    }

    fn resolve_target_uncached(&self, model: &str) -> ResolvedRule {
        if model.is_empty() || model == "unknown" || model == "compaction" || model == "(上下文压缩)" {
            return ResolvedRule::Unpriced;
        }
        let exact = canonical_exact_key(model);
        let norm = strip_effort_suffix_slice(&exact);
        if norm.is_empty() || norm == "unknown" || norm == "compaction" {
            return ResolvedRule::Unpriced;
        }

        // 1. Exact custom key match (preserves effort suffix like `gemini-4-neon-xhigh`).
        if let Some((idx, _)) = self
            .custom_rules
            .iter()
            .enumerate()
            .find(|(_, r)| r.exact_key == exact)
        {
            return ResolvedRule::CustomExact(idx);
        }

        // 2. Prefix/family custom match (longest matching prefix wins; skip rules explicitly scoped to an effort suffix).
        let mut best_custom: Option<(usize, usize)> = None;
        for (idx, rule) in self.custom_rules.iter().enumerate() {
            if rule.has_effort_suffix {
                continue;
            }
            if matches_model_prefix(norm, &rule.prefix) {
                let take = match best_custom {
                    None => true,
                    Some((_, prev_len)) => rule.prefix.len() > prev_len,
                };
                if take {
                    best_custom = Some((idx, rule.prefix.len()));
                }
            }
        }
        if let Some((idx, _)) = best_custom {
            return ResolvedRule::CustomPrefix(idx);
        }

        // 3. Offline LiteLLM catalog exact match, then longest-prefix match.
        if let Some((idx, _)) = self
            .litellm_rules
            .iter()
            .enumerate()
            .find(|(_, r)| r.exact_key == exact)
        {
            return ResolvedRule::LiteLlmExact(idx);
        }
        let mut best_litellm: Option<(usize, usize)> = None;
        for (idx, rule) in self.litellm_rules.iter().enumerate() {
            if rule.has_effort_suffix {
                continue;
            }
            if matches_model_prefix(norm, &rule.prefix) {
                let take = match best_litellm {
                    None => true,
                    Some((_, prev_len)) => rule.prefix.len() > prev_len,
                };
                if take {
                    best_litellm = Some((idx, rule.prefix.len()));
                }
            }
        }
        if let Some((idx, _)) = best_litellm {
            return ResolvedRule::LiteLlmPrefix(idx);
        }

        // 4. Built-in public API catalog.
        for (idx, spec) in BUILTIN_SPECS.iter().enumerate() {
            for &p in spec.prefixes {
                if matches_model_prefix(&exact, p) || matches_model_prefix(norm, p) {
                    return ResolvedRule::Builtin(idx);
                }
            }
        }
        ResolvedRule::Unpriced
    }

    pub fn resolve_detail(
        &self,
        model: &str,
        total_input_tokens: u64,
        date: Option<NaiveDate>,
    ) -> Option<(ModelRate, PriceSource, String)> {
        match self.resolve_target(model) {
            ResolvedRule::CustomExact(idx) => {
                let rule = &self.custom_rules[idx];
                Some((
                    rule.resolve(total_input_tokens),
                    PriceSource::CustomExact,
                    rule.raw_key.clone(),
                ))
            }
            ResolvedRule::CustomPrefix(idx) => {
                let rule = &self.custom_rules[idx];
                Some((
                    rule.resolve(total_input_tokens),
                    PriceSource::CustomPrefix,
                    rule.raw_key.clone(),
                ))
            }
            ResolvedRule::LiteLlmExact(idx) => {
                let rule = &self.litellm_rules[idx];
                Some((
                    rule.resolve(total_input_tokens),
                    PriceSource::LiteLlmExact,
                    rule.raw_key.clone(),
                ))
            }
            ResolvedRule::LiteLlmPrefix(idx) => {
                let rule = &self.litellm_rules[idx];
                Some((
                    rule.resolve(total_input_tokens),
                    PriceSource::LiteLlmPrefix,
                    rule.raw_key.clone(),
                ))
            }
            ResolvedRule::Builtin(idx) => {
                let spec = &BUILTIN_SPECS[idx];
                Some((
                    spec.resolve(total_input_tokens, date),
                    PriceSource::Builtin,
                    spec.display.to_string(),
                ))
            }
            ResolvedRule::Unpriced => None,
        }
    }

    pub fn resolve_rate(&self, model: &str, total_input_tokens: u64, date: Option<NaiveDate>) -> Option<ModelRate> {
        match self.resolve_target(model) {
            ResolvedRule::CustomExact(idx) | ResolvedRule::CustomPrefix(idx) => {
                Some(self.custom_rules[idx].resolve(total_input_tokens))
            }
            ResolvedRule::LiteLlmExact(idx) | ResolvedRule::LiteLlmPrefix(idx) => {
                Some(self.litellm_rules[idx].resolve(total_input_tokens))
            }
            ResolvedRule::Builtin(idx) => Some(BUILTIN_SPECS[idx].resolve(total_input_tokens, date)),
            ResolvedRule::Unpriced => None,
        }
    }

    pub fn price_turn(
        &self,
        model: &str,
        input_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        output_tokens: u64,
        date: Option<NaiveDate>,
    ) -> CostBreakdown {
        let ctx = input_tokens
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens);
        match self.resolve_rate(model, ctx, date) {
            Some(rate) => rate.calculate(input_tokens, cache_read_tokens, cache_write_tokens, output_tokens),
            None => CostBreakdown::unpriced(),
        }
    }

    /// Builds a [`CostBreakdown`] whose `total_usd()` matches a native log-reported `native_usd`.
    /// When a catalog rate exists for `model`, distributes `native_usd` proportionally across
    /// input / cache_read / cache_write / output so breakdown charts remain meaningful while
    /// preserving the exact native total.
    #[allow(clippy::too_many_arguments)]
    pub fn breakdown_from_native_usd(
        &self,
        model: &str,
        input_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        cache_write_1h_tokens: u64,
        output_tokens: u64,
        date: Option<NaiveDate>,
        native_usd: f64,
    ) -> CostBreakdown {
        let ctx = input_tokens
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens);
        self.breakdown_from_native_usd_with_ctx(model, input_tokens, cache_read_tokens, cache_write_tokens,
            cache_write_1h_tokens, output_tokens, date, native_usd, ctx)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn breakdown_from_native_usd_with_ctx(
        &self,
        model: &str,
        input_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        cache_write_1h_tokens: u64,
        output_tokens: u64,
        date: Option<NaiveDate>,
        native_usd: f64,
        ctx: u64,
    ) -> CostBreakdown {
        if !native_usd.is_finite() || native_usd < 0.0 {
            return CostBreakdown::unpriced();
        }
        if native_usd == 0.0 {
            return CostBreakdown::default();
        }
        if let Some(rate) = self.resolve_rate(model, ctx, date) {
            let cw_1h = cache_write_1h_tokens.min(cache_write_tokens);
            let cw_5m = cache_write_tokens.saturating_sub(cw_1h);
            let mut calc = rate.calculate(input_tokens, cache_read_tokens, cw_5m, output_tokens);
            if cw_1h > 0 {
                calc.cache_write_usd += (cw_1h as f64 / 1_000_000.0) * (rate.input * 2.0);
            }
            let calc_tot = calc.total_usd();
            if calc_tot > 1e-12 {
                let scale = native_usd / calc_tot;
                return CostBreakdown {
                    input_usd: calc.input_usd * scale,
                    cache_read_usd: calc.cache_read_usd * scale,
                    cache_write_usd: calc.cache_write_usd * scale,
                    output_usd: calc.output_usd * scale,
                    cache_saved_usd: calc.cache_saved_usd * scale,
                    unpriced_calls: 0,
                };
            }
        }
        if output_tokens == 0 && input_tokens > 0 {
            CostBreakdown {
                input_usd: native_usd,
                ..Default::default()
            }
        } else {
            CostBreakdown {
                output_usd: native_usd,
                ..Default::default()
            }
        }
    }

    pub fn rate_label(&self, model: &str, date: Option<NaiveDate>) -> Option<String> {
        let (r, src, _) = self.resolve_detail(model, 0, date)?;
        let tag = if src.is_custom() {
            " [自定义]"
        } else if src.is_litellm() {
            " [LiteLLM]"
        } else {
            ""
        };
        if r.cache_write > 0.0 && (r.cache_write - r.input).abs() > 1e-6 {
            Some(format!(
                "入{} · 缓读{} · 缓写{} · 出{}/M{}",
                fmt_rate(r.input),
                fmt_rate(r.cache_read),
                fmt_rate(r.cache_write),
                fmt_rate(r.output),
                tag,
            ))
        } else {
            Some(format!(
                "入{} · 缓读{} · 出{}/M{}",
                fmt_rate(r.input),
                fmt_rate(r.cache_read),
                fmt_rate(r.output),
                tag,
            ))
        }
    }

    /// Builds the full UI pricing table: observed + custom rules first, followed by built-in references.
    pub fn build_table(&self, observed_models: &[String], date: NaiveDate) -> Vec<PricingTableRow> {
        let mut rows = Vec::new();
        let mut seen_exact: HashSet<String> = HashSet::new();
        let mut covered_builtins: HashSet<&'static str> = HashSet::new();

        // 1. Models actually observed in local transcripts (excluding compaction/unknown).
        for model in observed_models {
            let exact = canonical_exact_key(model);
            if exact.is_empty() || exact == "unknown" || exact == "compaction" || model == "(上下文压缩)" {
                continue;
            }
            if !seen_exact.insert(exact) {
                continue;
            }
            match self.resolve_detail(model, 0, Some(date)) {
                Some((rate, src, matched)) => {
                    let note = if src.is_litellm() {
                        "LiteLLM 离线"
                    } else {
                        BUILTIN_SPECS
                            .iter()
                            .find(|s| s.display == matched)
                            .map(|s| s.note)
                            .unwrap_or("")
                    };
                    rows.push(PricingTableRow {
                        model: model.clone(),
                        source: src,
                        matched_rule: matched.clone(),
                        rate: Some(rate),
                        is_reference: false,
                        custom_key: if src.is_custom() { Some(matched) } else { None },
                        note: note.to_string(),
                    });
                }
                None => {
                    rows.push(PricingTableRow {
                        model: model.clone(),
                        source: PriceSource::Unpriced,
                        matched_rule: "-".to_string(),
                        rate: None,
                        is_reference: false,
                        custom_key: None,
                        note: "点击设价".to_string(),
                    });
                }
            }
        }

        // 2. Custom rules from pricing.json not already listed as exact observed models.
        let mut sorted_custom = self.custom_rules.clone();
        sorted_custom.sort_by(|a, b| a.raw_key.cmp(&b.raw_key));
        for rule in &sorted_custom {
            if seen_exact.insert(rule.exact_key.clone()) {
                let src = if rule.has_effort_suffix {
                    PriceSource::CustomExact
                } else {
                    PriceSource::CustomPrefix
                };
                for spec in BUILTIN_SPECS {
                    if spec.prefixes.iter().any(|p| *p == rule.prefix) {
                        covered_builtins.insert(spec.display);
                    }
                }
                rows.push(PricingTableRow {
                    model: rule.raw_key.clone(),
                    source: src,
                    matched_rule: rule.raw_key.clone(),
                    rate: Some(rule.base),
                    is_reference: false,
                    custom_key: Some(rule.raw_key.clone()),
                    note: "pricing.json".to_string(),
                });
            }
        }

        // 3. Remaining built-in catalog reference entries.
        for spec in BUILTIN_SPECS {
            if covered_builtins.contains(spec.display) {
                continue;
            }
            let exact = canonical_exact_key(spec.display);
            if !seen_exact.insert(exact) {
                continue;
            }
            let (rate, src, matched) = self
                .resolve_detail(spec.display, 0, Some(date))
                .unwrap_or((spec.resolve(0, Some(date)), PriceSource::Builtin, spec.display.to_string()));
            rows.push(PricingTableRow {
                model: spec.display.to_string(),
                source: src,
                matched_rule: matched.clone(),
                rate: Some(rate),
                is_reference: true,
                custom_key: if src.is_custom() { Some(matched) } else { None },
                note: spec.note.to_string(),
            });
        }

        rows
    }
}

fn round_rate(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

pub fn fmt_rate_plain(v: f64) -> String {
    let r = round_rate(v);
    let s = format!("{r:.4}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed.contains('.') {
        let dec = trimmed.split('.').nth(1).map(|d| d.len()).unwrap_or(0);
        if dec < 2 {
            format!("{r:.2}")
        } else {
            trimmed.to_string()
        }
    } else {
        format!("{r:.2}")
    }
}

fn fmt_rate(v: f64) -> String {
    format!("${}", fmt_rate_plain(v))
}

const EFFORT_SUFFIXES: &[&str] = &[
    "-xhigh", "-high", "-medium", "-med", "-low", "-minimal", "-max", "-none",
];

const PROVIDER_PREFIXES: &[&str] = &[
    "us.anthropic.",
    "eu.anthropic.",
    "global.anthropic.",
    "anthropic.",
];

/// Canonical lowercase key keeping effort suffixes intact (for exact per-model matching).
/// Strips path prefixes (`org/model`), Bedrock/Vertex provider prefixes (`us.anthropic.`, etc.),
/// and normalizes `@`, `.`, `_` separators to `-`.
pub fn canonical_exact_key(raw: &str) -> String {
    let mut s = raw.trim().to_ascii_lowercase();
    if let Some((_, after)) = s.rsplit_once('/') {
        s = after.to_string();
    }
    for pfx in PROVIDER_PREFIXES {
        if let Some(stripped) = s.strip_prefix(pfx) {
            s = stripped.to_string();
            break;
        }
    }
    s.replace(['@', '.', '_'], "-")
}

fn strip_effort_suffix_slice(exact: &str) -> &str {
    for suffix in EFFORT_SUFFIXES {
        if let Some(stripped) = exact.strip_suffix(suffix) {
            if !stripped.is_empty() {
                // Qwen's model tier names legitimately end in `-max` (e.g. `qwen-max`, `qwen3-max`).
                if *suffix == "-max" && stripped.starts_with("qwen") {
                    continue;
                }
                return stripped;
            }
        }
    }
    exact
}

/// Normalize model names to lowercase hyphen-separated base tokens for family/prefix matching.
pub fn normalize_model_key(raw: &str) -> String {
    let exact = canonical_exact_key(raw);
    let stripped = strip_effort_suffix_slice(&exact);
    if stripped.len() == exact.len() {
        exact
    } else {
        stripped.to_string()
    }
}

fn matches_model_prefix(norm: &str, prefix: &str) -> bool {
    if norm == prefix {
        return true;
    }
    if let Some(rest) = norm.strip_prefix(prefix) {
        return rest.starts_with('-');
    }
    false
}

fn regular_file_sig(path: &Path) -> Option<FileSig> {
    let s = crate::sources::stat_regular_file_fast(path)?;
    Some(FileSig {
        mtime_secs: s.mtime_secs,
        mtime_nanos: s.mtime_nanos,
        len: s.len,
    })
}

const MAX_PRICING_FILE_BYTES: u64 = 32 * 1024 * 1024;

fn load_custom_rules(path: &Path) -> Vec<CustomRateRule> {
    if regular_file_sig(path).is_none_or(|s| s.len == 0 || s.len > MAX_PRICING_FILE_BYTES) {
        return Vec::new();
    }
    let Ok(mut fh) = File::open(path) else {
        return Vec::new();
    };
    let mut text = String::new();
    if fh.read_to_string(&mut text).is_err() {
        return Vec::new();
    }
    parse_custom_rules_json(&text)
}

fn load_litellm_rules(path: &Path) -> Vec<CustomRateRule> {
    if regular_file_sig(path).is_none_or(|s| s.len == 0 || s.len > MAX_PRICING_FILE_BYTES) {
        return Vec::new();
    }
    let Ok(mut fh) = File::open(path) else {
        return Vec::new();
    };
    let mut text = String::new();
    if fh.read_to_string(&mut text).is_err() {
        return Vec::new();
    }
    parse_litellm_rules_json(&text)
}

fn litellm_key_priority(raw_key: &str) -> u8 {
    let low = raw_key.trim().to_ascii_lowercase();
    if !low.contains('/') && !low.contains("anthropic.") {
        return 0;
    }
    for direct in [
        "anthropic/",
        "openai/",
        "gemini/",
        "google/",
        "xai/",
        "deepseek/",
        "dashscope/",
        "qwen/",
        "zai/",
        "zhipu/",
        "moonshot/",
        "minimax/",
        "volcengine/",
        "bytedance/",
        "doubao/",
    ] {
        if low.starts_with(direct) {
            return 1;
        }
    }
    2
}

fn parse_litellm_rate_entry(
    obj: &serde_json::Map<String, Value>,
) -> Option<(ModelRate, Option<u64>, Option<ModelRate>)> {
    if let Some(mode) = obj.get("mode").and_then(Value::as_str) {
        let m = mode.trim().to_ascii_lowercase();
        if !m.is_empty() && !matches!(m.as_str(), "chat" | "completion" | "responses") {
            return None;
        }
    }
    let in_per_tok = json_non_neg_f64(obj.get("input_cost_per_token"))?;
    let out_per_tok = json_non_neg_f64(obj.get("output_cost_per_token"))?;
    let cr_per_tok = json_non_neg_f64(obj.get("cache_read_input_token_cost")).unwrap_or(0.0);
    let cw_per_tok =
        json_non_neg_f64(obj.get("cache_creation_input_token_cost")).unwrap_or(in_per_tok);

    const PER_M: f64 = 1_000_000.0;
    let base = ModelRate::new(
        in_per_tok * PER_M,
        cr_per_tok * PER_M,
        cw_per_tok * PER_M,
        out_per_tok * PER_M,
    );

    let (long_threshold, long_rate) = if let (Some(li), Some(lo)) = (
        json_non_neg_f64(obj.get("input_cost_per_token_above_200k_tokens")),
        json_non_neg_f64(obj.get("output_cost_per_token_above_200k_tokens")),
    ) {
        let lcr = json_non_neg_f64(obj.get("cache_read_input_token_cost_above_200k_tokens"))
            .unwrap_or(cr_per_tok);
        let lcw = json_non_neg_f64(obj.get("cache_creation_input_token_cost_above_200k_tokens"))
            .unwrap_or(li);
        (
            Some(200_000),
            Some(ModelRate::new(li * PER_M, lcr * PER_M, lcw * PER_M, lo * PER_M)),
        )
    } else if let (Some(li), Some(lo)) = (
        json_non_neg_f64(obj.get("input_cost_per_token_above_128k_tokens")),
        json_non_neg_f64(obj.get("output_cost_per_token_above_128k_tokens")),
    ) {
        let lcr = json_non_neg_f64(obj.get("cache_read_input_token_cost_above_128k_tokens"))
            .unwrap_or(cr_per_tok);
        let lcw = json_non_neg_f64(obj.get("cache_creation_input_token_cost_above_128k_tokens"))
            .unwrap_or(li);
        (
            Some(128_000),
            Some(ModelRate::new(li * PER_M, lcr * PER_M, lcw * PER_M, lo * PER_M)),
        )
    } else {
        (None, None)
    };

    if std::iter::once(base).chain(long_rate).any(|rate| {
        [rate.input, rate.cache_read, rate.cache_write, rate.output].iter().any(|v| !v.is_finite())
    }) {
        return None;
    }
    Some((base, long_threshold, long_rate))
}

/// Parses an offline LiteLLM `model_prices_and_context_window.json` payload into normalized
/// rate rules, skipping non-chat modes and preferring canonical direct provider keys over resellers.
fn parse_litellm_rules_json(text: &str) -> Vec<CustomRateRule> {
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(trimmed) else {
        return Vec::new();
    };
    let map = root
        .get("models")
        .and_then(Value::as_object)
        .unwrap_or(&root);

    let mut best_by_exact: HashMap<String, (u8, CustomRateRule)> = HashMap::new();
    for (k, v) in map {
        let raw_k = k.trim();
        if raw_k.is_empty() || raw_k.eq_ignore_ascii_case("sample_spec") {
            continue;
        }
        let Some(obj) = v.as_object() else { continue };
        let Some((base, long_threshold, long_rate)) = parse_litellm_rate_entry(obj) else {
            continue;
        };
        let exact_key = canonical_exact_key(raw_k);
        let prefix = normalize_model_key(raw_k);
        if prefix.is_empty() {
            continue;
        }
        let has_effort_suffix = exact_key != prefix;
        let prio = litellm_key_priority(raw_k);
        let rule = CustomRateRule {
            raw_key: raw_k.to_string(),
            exact_key: exact_key.clone(),
            prefix,
            has_effort_suffix,
            base,
            long_threshold,
            long_rate,
        };
        let replace = match best_by_exact.get(&exact_key) {
            None => true,
            Some((prev_prio, prev_rule)) => {
                prio < *prev_prio
                    || (prio == *prev_prio && raw_k.len() < prev_rule.raw_key.len())
            }
        };
        if replace {
            best_by_exact.insert(exact_key, (prio, rule));
        }
    }

    let mut rules: Vec<CustomRateRule> = best_by_exact.into_values().map(|(_, r)| r).collect();
    rules.sort_by(|a, b| a.exact_key.cmp(&b.exact_key));
    rules
}

fn parse_custom_rules_json(text: &str) -> Vec<CustomRateRule> {
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(trimmed) else {
        return Vec::new();
    };
    let map = root
        .get("models")
        .and_then(Value::as_object)
        .unwrap_or(&root);

    let mut rules = Vec::new();
    for (k, v) in map {
        let raw_k = k.trim();
        if raw_k.is_empty() || raw_k.eq_ignore_ascii_case("sample_spec") {
            continue;
        }
        let Some(obj) = v.as_object() else { continue };
        let (base, long_threshold, long_rate) = if let Some(b) = parse_rate_obj(obj) {
            let lt = obj.get("long_context_threshold").and_then(Value::as_u64);
            let lr = obj
                .get("long_context")
                .and_then(Value::as_object)
                .and_then(parse_rate_obj);
            (b, lt, lr)
        } else if let Some(litellm) = parse_litellm_rate_entry(obj) {
            litellm
        } else {
            continue;
        };
        let exact_key = canonical_exact_key(raw_k);
        let prefix = normalize_model_key(raw_k);
        if prefix.is_empty() {
            continue;
        }
        let has_effort_suffix = exact_key != prefix;
        rules.push(CustomRateRule {
            raw_key: raw_k.to_string(),
            exact_key,
            prefix,
            has_effort_suffix,
            base,
            long_threshold,
            long_rate,
        });
    }
    rules
}

fn load_pricing_json_object(path: &Path) -> (Map<String, Value>, Map<String, Value>) {
    if regular_file_sig(path).is_none() {
        return (Map::new(), Map::new());
    }
    if let Ok(text) = fs::read_to_string(path) {
        if let Ok(Value::Object(mut root)) = serde_json::from_str::<Value>(&text) {
            if let Some(Value::Object(models)) = root.remove("models") {
                return (root, models);
            }
            // Legacy flat format: migrate keys that look like rate objects into "models".
            let mut models = Map::new();
            let mut keep_root = Map::new();
            for (k, v) in root {
                if v.as_object().and_then(parse_rate_obj).is_some() {
                    models.insert(k, v);
                } else {
                    keep_root.insert(k, v);
                }
            }
            return (keep_root, models);
        }
    }
    (Map::new(), Map::new())
}

fn write_pricing_json_object(path: &Path, root: &Map<String, Value>) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err("拒绝写入符号链接 pricing.json".to_string());
        }
    }
    let payload = serde_json::to_string_pretty(&Value::Object(root.clone()))
        .map_err(|e| format!("序列化失败: {e}"))?;
    crate::quota::atomic_write_json(path, &format!("{payload}\n"))
}

fn parse_rate_obj(obj: &serde_json::Map<String, Value>) -> Option<ModelRate> {
    let input = json_non_neg_f64(obj.get("input"))?;
    let output = json_non_neg_f64(obj.get("output"))?;
    let cache_read = json_non_neg_f64(obj.get("cache_read")).unwrap_or(0.0);
    let cache_write = json_non_neg_f64(obj.get("cache_write")).unwrap_or(input);
    Some(ModelRate::new(input, cache_read, cache_write, output))
}

fn json_non_neg_f64(v: Option<&Value>) -> Option<f64> {
    let f = v?.as_f64()?;
    if f.is_finite() && f >= 0.0 {
        Some(f)
    } else {
        None
    }
}

// ---------- USD Formatting ----------

fn fmt_usd_with_commas(v: f64) -> String {
    let rounded = (v * 100.0).round() as u64;
    let dollars = rounded / 100;
    let cents = rounded % 100;
    let d_str = crate::stats::fmt_commas(dollars);
    format!("${d_str}.{cents:02}")
}

pub fn fmt_usd_compact(v: f64) -> String {
    if !v.is_finite() || v <= 0.0 {
        return "$0.00".to_string();
    }
    if v >= 10_000.0 {
        format!("${:.1}K", v / 1_000.0)
    } else if v >= 1_000.0 {
        format!("${:.2}K", v / 1_000.0)
    } else if v >= 0.01 {
        format!("${v:.2}")
    } else if v >= 0.001 {
        format!("${v:.3}")
    } else {
        "<$0.001".to_string()
    }
}

pub fn fmt_usd_precise(v: f64) -> String {
    if !v.is_finite() || v <= 0.0 {
        return "$0.00".to_string();
    }
    if v >= 1_000.0 {
        fmt_usd_with_commas(v)
    } else if v >= 0.01 {
        format!("${v:.2}")
    } else if v >= 0.0001 {
        format!("${v:.4}")
    } else {
        "<$0.0001".to_string()
    }
}

pub fn fmt_usd(v: f64, human: bool) -> String {
    if human {
        fmt_usd_compact(v)
    } else {
        fmt_usd_precise(v)
    }
}

pub fn fmt_cost(cost: &CostBreakdown, calls: u64, human: bool) -> String {
    if calls == 0 {
        return "$0.00".to_string();
    }
    if cost.is_fully_unpriced(calls) {
        return "-".to_string();
    }
    let mut s = fmt_usd(cost.total_usd(), human);
    if cost.has_unpriced() {
        s.push('*');
    }
    s
}

pub fn fmt_cost_compact(cost: &CostBreakdown, calls: u64) -> String {
    fmt_cost(cost, calls, true)
}

pub fn fmt_usd_axis(v: f64, max_v: f64) -> String {
    if !v.is_finite() || v <= 0.0 {
        return "$0".to_string();
    }
    if max_v >= 1_000.0 {
        format!("${:.1}K", v / 1_000.0)
    } else if max_v >= 100.0 {
        format!("${:.0}", v)
    } else if max_v >= 10.0 {
        format!("${:.1}", v)
    } else if max_v >= 0.10 {
        format!("${:.2}", v)
    } else {
        format!("${:.3}", v)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn oversized_litellm_rate_is_rejected() {
        let rules = parse_litellm_rules_json(r#"{"huge":{"input_cost_per_token":1e308,"output_cost_per_token":1}}"#);
        assert!(rules.is_empty());
        assert_eq!(ModelRate::new(f64::INFINITY, 0.0, 0.0, 1.0).calculate(0, 0, 0, 1).unpriced_calls, 1);
    }
    use super::*;

    #[test]
    fn test_builtin_rates_and_normalization() {
        let cat = PricingCatalog::new(None);
        let d_nov = NaiveDate::from_ymd_opt(2026, 11, 22);
        let d_dec = NaiveDate::from_ymd_opt(2026, 12, 5);

        let neon = cat.resolve_rate("gemini-4-neon-xhigh", 500_000, d_nov).unwrap();
        assert_eq!(neon, ModelRate::new(3.0, 0.15, 3.0, 15.0));

        let neon_hi = cat.resolve_rate("gemini-4-neon-high", 10_000, d_nov).unwrap();
        assert_eq!(neon_hi, neon);

        // Carbon intro vs standard by date
        let carb_nov = cat.resolve_rate("gemini-4-carbon-high", 100_000, d_nov).unwrap();
        assert_eq!(carb_nov, ModelRate::new(2.0, 0.10, 2.0, 10.0));
        let carb_dec = cat.resolve_rate("gemini-4-carbon-high", 100_000, d_dec).unwrap();
        assert_eq!(carb_dec, ModelRate::new(4.0, 0.20, 4.0, 20.0));

        // Claude Opus 5.5
        let opus = cat.resolve_rate("claude-opus-5-5-high", 240_000, d_nov).unwrap();
        assert_eq!(opus, ModelRate::new(4.0, 0.20, 5.0, 20.0));

        // Gemini 3.1 Pro long context tier (>200K)
        let pro_short = cat.resolve_rate("gemini-3.1-pro-preview", 150_000, d_nov).unwrap();
        let pro_long = cat.resolve_rate("gemini-3.1-pro-preview", 250_000, d_nov).unwrap();
        assert_eq!(pro_short.input, 2.0);
        assert_eq!(pro_long.input, 4.0);

        // Unknown model returns None
        assert!(cat.resolve_rate("mystery-model-9", 10_000, d_nov).is_none());
    }

    #[test]
    fn test_cost_calculation_and_cache_savings() {
        let cat = PricingCatalog::new(None);
        let c = cat.price_turn("gemini-4-neon-xhigh", 1_000_000, 10_000_000, 0, 500_000, None);
        assert!((c.input_usd - 3.0).abs() < 1e-9);
        assert!((c.cache_read_usd - 1.5).abs() < 1e-9);
        assert!((c.output_usd - 7.5).abs() < 1e-9);
        assert!((c.total_usd() - 12.0).abs() < 1e-9);
        assert!((c.non_cached_usd() - 10.5).abs() < 1e-9);
        assert!((c.cache_saved_usd - 28.5).abs() < 1e-9);
        assert_eq!(c.unpriced_calls, 0);

        let unk = cat.price_turn("unknown-x", 10_000, 0, 0, 5_000, None);
        assert_eq!(unk.unpriced_calls, 1);
        assert_eq!(unk.total_usd(), 0.0);
    }

    #[test]
    fn test_exact_vs_prefix_custom_override_and_persistence() {
        let path = std::env::temp_dir().join(format!("agy_gauge_pricing_rw_{}.json", std::process::id()));
        let _ = fs::remove_file(&path);

        let mut cat = PricingCatalog::new(Some(path.clone()));
        // Set family prefix override
        cat.upsert_custom_rule("gemini-4-neon", ModelRate::new(2.5, 0.12, 2.5, 12.5))
            .unwrap();
        // Set exact effort-specific override
        cat.upsert_custom_rule("gemini-4-neon-xhigh", ModelRate::new(6.0, 0.30, 6.0, 30.0))
            .unwrap();

        // Exact wins for xhigh, prefix applies to high
        let (rx, sx, _) = cat.resolve_detail("gemini-4-neon-xhigh", 0, None).unwrap();
        let (rh, sh, _) = cat.resolve_detail("gemini-4-neon-high", 0, None).unwrap();
        assert_eq!(sx, PriceSource::CustomExact);
        assert_eq!(rx.input, 6.0);
        assert_eq!(sh, PriceSource::CustomPrefix);
        assert_eq!(rh.input, 2.5);

        // Table includes observed + custom + remaining built-in references
        let d = NaiveDate::from_ymd_opt(2026, 11, 22).unwrap();
        let table = cat.build_table(&["gemini-4-neon-xhigh".into(), "brand-new-model".into()], d);
        assert_eq!(table[0].model, "gemini-4-neon-xhigh");
        assert_eq!(table[0].source, PriceSource::CustomExact);
        assert_eq!(table[1].model, "brand-new-model");
        assert_eq!(table[1].source, PriceSource::Unpriced);
        assert!(table.iter().any(|r| r.is_reference && r.model == "claude-opus-5-5"));

        // Removing exact rule reverts xhigh to prefix rule; removing prefix reverts to built-in $3
        assert!(cat.remove_custom_rule("gemini-4-neon-xhigh").unwrap());
        assert_eq!(cat.resolve_rate("gemini-4-neon-xhigh", 0, None).unwrap().input, 2.5);
        assert!(cat.remove_custom_rule("gemini-4-neon").unwrap());
        assert_eq!(cat.resolve_rate("gemini-4-neon-xhigh", 0, None).unwrap().input, 3.0);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_custom_pricing_json_override() {
        let json = r#"{
            "models": {
                "gemini-4-neon": { "input": 1.0, "cache_read": 0.05, "output": 5.0 },
                "my-private-model": {
                    "input": 2.0,
                    "cache_read": 0.2,
                    "output": 8.0,
                    "long_context_threshold": 100000,
                    "long_context": { "input": 4.0, "cache_read": 0.4, "output": 16.0 }
                }
            }
        }"#;
        let rules = parse_custom_rules_json(json);
        let cat = PricingCatalog {
            override_path: None,
            override_sig: None,
            custom_rules: rules,
            litellm_path: None,
            litellm_sig: None,
            litellm_rules: Vec::new(),
            rate_cache: RefCell::new(HashMap::new()),
        };
        let r1 = cat.resolve_rate("gemini-4-neon-xhigh", 10_000, None).unwrap();
        assert_eq!(r1.input, 1.0);
        assert_eq!(r1.output, 5.0);

        let r2_s = cat.resolve_rate("my-private-model-high", 50_000, None).unwrap();
        let r2_l = cat.resolve_rate("my-private-model-high", 150_000, None).unwrap();
        assert_eq!(r2_s.input, 2.0);
        assert_eq!(r2_l.input, 4.0);
    }

    #[test]
    fn test_usd_formatting() {
        assert_eq!(fmt_usd_compact(0.0), "$0.00");
        assert_eq!(fmt_usd_compact(0.0004), "<$0.001");
        assert_eq!(fmt_usd_compact(0.0042), "$0.004");
        assert_eq!(fmt_usd_compact(12.345), "$12.35");
        assert_eq!(fmt_usd_compact(1480.0), "$1.48K");
        assert_eq!(fmt_usd_precise(1480.5), "$1,480.50");
        assert_eq!(fmt_usd_precise(0.0004), "$0.0004");
        assert_eq!(fmt_usd_axis(0.0, 5.0), "$0");
        assert_eq!(fmt_usd_axis(2.5, 5.0), "$2.50");
        assert_eq!(fmt_usd_axis(125.0, 250.0), "$125");
        assert_eq!(fmt_rate_plain(0.075), "0.075");
        assert_eq!(fmt_rate_plain(3.0), "3.00");
    }

    #[test]
    fn test_openai_codex_and_gemini2_builtin_rates_and_prefix_ordering() {
        let cat = PricingCatalog::new(None);
        let cases: &[(&str, &str, ModelRate)] = &[
            // OpenAI / Codex GPT-5 family — none may be shadowed by "gpt-5"
            ("gpt-5.4", "gpt-5.4", ModelRate::new(2.50, 0.25, 2.50, 15.00)),
            ("gpt-5.4-2026-03-05", "gpt-5.4", ModelRate::new(2.50, 0.25, 2.50, 15.00)),
            ("gpt-5.3-codex", "gpt-5.3-codex", ModelRate::new(1.75, 0.175, 1.75, 14.00)),
            ("gpt-5.3-codex-high", "gpt-5.3-codex", ModelRate::new(1.75, 0.175, 1.75, 14.00)),
            ("gpt-5.2-codex", "gpt-5.2-codex", ModelRate::new(1.75, 0.175, 1.75, 14.00)),
            ("gpt-5.2", "gpt-5.2", ModelRate::new(1.75, 0.175, 1.75, 14.00)),
            ("gpt-5.2-2025-12-11", "gpt-5.2", ModelRate::new(1.75, 0.175, 1.75, 14.00)),
            ("gpt-5.1-codex-mini", "gpt-5.1-codex-mini", ModelRate::new(0.25, 0.025, 0.25, 2.00)),
            ("gpt-5.1-codex", "gpt-5.1-codex", ModelRate::new(1.25, 0.125, 1.25, 10.00)),
            ("gpt-5.1", "gpt-5.1", ModelRate::new(1.25, 0.125, 1.25, 10.00)),
            ("gpt-5-codex", "gpt-5-codex", ModelRate::new(1.25, 0.125, 1.25, 10.00)),
            ("gpt-5-mini", "gpt-5-mini", ModelRate::new(0.25, 0.025, 0.25, 2.00)),
            ("gpt-5-nano", "gpt-5-nano", ModelRate::new(0.05, 0.005, 0.05, 0.40)),
            ("gpt-5", "gpt-5", ModelRate::new(1.25, 0.125, 1.25, 10.00)),
            ("gpt-5-2025-08-07", "gpt-5", ModelRate::new(1.25, 0.125, 1.25, 10.00)),
            ("codex-mini-latest", "codex-mini-latest", ModelRate::new(1.50, 0.375, 1.50, 6.00)),
            ("codex-mini-2025-05-16", "codex-mini-latest", ModelRate::new(1.50, 0.375, 1.50, 6.00)),
            // OpenAI GPT-4.1 family — mini/nano must not be shadowed by gpt-4.1
            ("gpt-4.1-mini", "gpt-4.1-mini", ModelRate::new(0.40, 0.10, 0.40, 1.60)),
            ("gpt-4.1-nano", "gpt-4.1-nano", ModelRate::new(0.10, 0.025, 0.10, 0.40)),
            ("gpt-4.1", "gpt-4.1", ModelRate::new(2.00, 0.50, 2.00, 8.00)),
            ("gpt-4.1-2025-04-14", "gpt-4.1", ModelRate::new(2.00, 0.50, 2.00, 8.00)),
            // Gemini 2.0 family — flash-lite must not be shadowed by flash
            ("gemini-2.0-flash-lite", "gemini-2.0-flash-lite", ModelRate::new(0.075, 0.01875, 0.075, 0.30)),
            ("gemini-2.0-flash-lite-001", "gemini-2.0-flash-lite", ModelRate::new(0.075, 0.01875, 0.075, 0.30)),
            ("gemini-2.0-flash", "gemini-2.0-flash", ModelRate::new(0.10, 0.025, 0.10, 0.40)),
            ("gemini-2.0-flash-001", "gemini-2.0-flash", ModelRate::new(0.10, 0.025, 0.10, 0.40)),
            // xAI Grok family — fast variant must not be shadowed by grok-4.7
            ("grok-4.7-build-fast", "grok-4.7-build-fast", ModelRate::new(1.36, 0.34, 1.36, 4.08)),
            ("grok-4.7", "grok-4.7", ModelRate::new(2.00, 0.50, 2.00, 6.00)),
            ("grok-4.6", "grok-4", ModelRate::new(3.00, 0.75, 3.00, 15.00)),
            ("grok-code-fast-1", "grok-code-fast-1", ModelRate::new(0.20, 0.02, 0.20, 1.50)),
        ];

        for &(model, expected_rule, expected_rate) in cases {
            let (rate, src, matched) = cat
                .resolve_detail(model, 50_000, None)
                .unwrap_or_else(|| panic!("expected builtin rate for {model}"));
            assert_eq!(src, PriceSource::Builtin, "source for {model}");
            assert_eq!(matched, expected_rule, "matched rule for {model}");
            assert_eq!(rate, expected_rate, "rate for {model}");
        }
        // Long-context tier (>200K) on Grok 4.7 Fast (1.5x) and Grok 4.7 (2x)
        assert_eq!(
            cat.resolve_rate("grok-4.7-build-fast", 250_000, None),
            Some(ModelRate::new(2.04, 0.51, 2.04, 6.12))
        );
        assert_eq!(
            cat.resolve_rate("grok-4.7", 250_000, None),
            Some(ModelRate::new(4.00, 1.00, 4.00, 12.00))
        );
    }

    #[test]
    fn test_bedrock_and_vertex_model_normalization() {
        assert_eq!(
            canonical_exact_key("us.anthropic.claude-sonnet-4-5-20250929-v1:0"),
            "claude-sonnet-4-5-20250929-v1:0"
        );
        assert_eq!(
            canonical_exact_key("EU.Anthropic.claude-opus-4-6-v1"),
            "claude-opus-4-6-v1"
        );
        assert_eq!(
            canonical_exact_key("global.anthropic.claude-haiku-4-5-20251001-v1:0"),
            "claude-haiku-4-5-20251001-v1:0"
        );
        assert_eq!(
            canonical_exact_key("anthropic.claude-3-5-haiku-20241022-v1:0"),
            "claude-3-5-haiku-20241022-v1:0"
        );
        assert_eq!(
            canonical_exact_key("bedrock/us.anthropic.claude-sonnet-4-5-20250929-v1:0"),
            "claude-sonnet-4-5-20250929-v1:0"
        );
        assert_eq!(
            canonical_exact_key("claude-sonnet-4-5@20250929"),
            "claude-sonnet-4-5-20250929"
        );
        assert_eq!(
            canonical_exact_key("projects/p/locations/us-east5/publishers/anthropic/models/claude-opus-4-6@20260205"),
            "claude-opus-4-6-20260205"
        );

        let cat = PricingCatalog::new(None);
        let (r_sonnet, _, m_sonnet) = cat
            .resolve_detail("us.anthropic.claude-sonnet-4-5-20250929-v1:0", 10_000, None)
            .unwrap();
        assert_eq!(m_sonnet, "claude-sonnet-4");
        assert_eq!(r_sonnet, ModelRate::new(3.00, 0.30, 3.75, 15.00));

        let (r_vertex, _, m_vertex) = cat
            .resolve_detail("claude-sonnet-4-5@20250929", 10_000, None)
            .unwrap();
        assert_eq!(m_vertex, "claude-sonnet-4");
        assert_eq!(r_vertex, ModelRate::new(3.00, 0.30, 3.75, 15.00));

        let (r_eu_opus, _, m_eu_opus) = cat
            .resolve_detail("eu.anthropic.claude-opus-4-6-v1", 10_000, None)
            .unwrap();
        assert_eq!(m_eu_opus, "claude-opus-4-6");
        assert_eq!(r_eu_opus, ModelRate::new(5.00, 0.50, 6.25, 25.00));

        let (r_global_haiku, _, m_global_haiku) = cat
            .resolve_detail("global.anthropic.claude-haiku-4-5-20251001-v1:0", 10_000, None)
            .unwrap();
        assert_eq!(m_global_haiku, "claude-haiku-4-5");
        assert_eq!(r_global_haiku, ModelRate::new(1.00, 0.10, 1.25, 5.00));

        let (r_bare_anth, _, m_bare_anth) = cat
            .resolve_detail("anthropic.claude-3-5-haiku-20241022-v1:0", 10_000, None)
            .unwrap();
        assert_eq!(m_bare_anth, "claude-3-5-haiku");
        assert_eq!(r_bare_anth, ModelRate::new(0.80, 0.08, 1.00, 4.00));
    }

    #[test]
    fn test_domestic_models_litellm_offline_import_and_priority() {
        let cat = PricingCatalog::new(None);
        let domestic_cases: &[(&str, &str, ModelRate)] = &[
            ("deepseek-v4-pro", "deepseek-v4-pro", ModelRate::new(0.66, 0.022, 0.66, 1.98)),
            ("deepseek-flash", "deepseek-flash", ModelRate::new(0.15, 0.003, 0.15, 0.60)),
            ("deepseek-reasoner", "deepseek-reasoner", ModelRate::new(0.55, 0.14, 0.55, 2.19)),
            ("deepseek-r1-0528", "deepseek-reasoner", ModelRate::new(0.55, 0.14, 0.55, 2.19)),
            ("deepseek-chat", "deepseek-chat", ModelRate::new(0.28, 0.028, 0.28, 0.42)),
            ("deepseek-v3.2", "deepseek-chat", ModelRate::new(0.28, 0.028, 0.28, 0.42)),
            ("qwen3-coder-flash", "qwen3-coder-flash", ModelRate::new(0.30, 0.03, 0.30, 1.50)),
            ("qwen3-coder-plus", "qwen3-coder", ModelRate::new(0.30, 0.03, 0.30, 1.20)),
            ("qwen3-max", "qwen3-max", ModelRate::new(2.00, 0.25, 2.00, 6.00)),
            ("qwen-max", "qwen3-max", ModelRate::new(2.00, 0.25, 2.00, 6.00)),
            ("qwen-plus", "qwen-plus", ModelRate::new(0.15, 0.016, 0.15, 0.47)),
            ("glm-5.3-flash", "glm-5.3-flash", ModelRate::new(0.15, 0.03, 0.15, 0.50)),
            ("glm-5.4", "glm-5.4", ModelRate::new(1.40, 0.26, 1.40, 4.40)),
            ("glm-4.7-flashx", "glm-4.7-flashx", ModelRate::new(0.07, 0.01, 0.07, 0.40)),
            ("glm-4.5-air", "glm-4.5-air", ModelRate::new(0.20, 0.03, 0.20, 1.10)),
            ("glm-4.7", "glm-4.7", ModelRate::new(0.60, 0.11, 0.60, 2.20)),
            ("kimi-k3", "kimi-k3", ModelRate::new(3.00, 0.30, 3.00, 15.00)),
            ("kimi-k2.7-code", "kimi-k2.7-code", ModelRate::new(0.95, 0.19, 0.95, 4.00)),
            ("kimi-k2-0905-preview", "kimi-k2", ModelRate::new(0.60, 0.15, 0.60, 2.50)),
        ];
        for &(model, expected_rule, expected_rate) in domestic_cases {
            let (rate, src, matched) = cat
                .resolve_detail(model, 50_000, None)
                .unwrap_or_else(|| panic!("expected builtin rate for {model}"));
            assert_eq!(src, PriceSource::Builtin, "source for {model}");
            assert_eq!(matched, expected_rule, "rule for {model}");
            assert_eq!(rate, expected_rate, "rate for {model}");
        }

        // Offline LiteLLM JSON import: skips sample_spec & embedding, prefers canonical over reseller,
        // overrides builtin, while custom pricing.json overrides LiteLLM.
        let base = std::env::temp_dir().join(format!(
            "gauge_litellm_pricing_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let litellm_file = base.join("model_prices_and_context_window.json");
        let custom_file = base.join("pricing.json");

        fs::write(
            &litellm_file,
            r#"{
                "sample_spec": { "input_cost_per_token": 0.0001, "output_cost_per_token": 0.0002, "mode": "chat" },
                "text-embedding-3-large": { "input_cost_per_token": 1.3e-7, "output_cost_per_token": 0.0, "mode": "embedding" },
                "openrouter/deepseek/deepseek-chat": { "input_cost_per_token": 9.0e-7, "output_cost_per_token": 9.0e-6, "mode": "chat" },
                "deepseek-chat": {
                    "input_cost_per_token": 2.7e-7,
                    "output_cost_per_token": 1.1e-6,
                    "cache_read_input_token_cost": 7.0e-8,
                    "mode": "chat"
                },
                "litellm-brand-new": {
                    "input_cost_per_token": 1.0e-6,
                    "output_cost_per_token": 4.0e-6,
                    "cache_read_input_token_cost": 1.0e-7,
                    "input_cost_per_token_above_200k_tokens": 2.0e-6,
                    "output_cost_per_token_above_200k_tokens": 8.0e-6,
                    "mode": "chat"
                }
            }"#,
        )
        .unwrap();
        fs::write(
            &custom_file,
            r#"{ "models": { "deepseek-chat": { "input": 0.25, "cache_read": 0.02, "output": 0.40 } } }"#,
        )
        .unwrap();

        let cat_ll = PricingCatalog::new(Some(custom_file.clone()))
            .with_litellm_path(Some(litellm_file.clone()));
        assert_eq!(cat_ll.litellm_rules_count(), 2);

        // Embedding and sample_spec skipped
        assert!(cat_ll.resolve_rate("text-embedding-3-large", 1_000, None).is_none());
        assert!(cat_ll.resolve_rate("sample_spec", 1_000, None).is_none());

        // Custom pricing.json beats LiteLLM
        let (r_ds, s_ds, _) = cat_ll.resolve_detail("deepseek-chat", 10_000, None).unwrap();
        assert_eq!(s_ds, PriceSource::CustomExact);
        assert!((r_ds.input - 0.25).abs() < 1e-6);

        // LiteLLM beats Builtin when not in custom pricing.json
        let cat_ll_only = PricingCatalog::new(None).with_litellm_path(Some(litellm_file));
        let (r_ds_ll, s_ds_ll, _) = cat_ll_only.resolve_detail("deepseek-chat", 10_000, None).unwrap();
        assert_eq!(s_ds_ll, PriceSource::LiteLlmExact);
        assert!((r_ds_ll.input - 0.27).abs() < 1e-6); // canonical beats openrouter 0.90!

        // LiteLLM long-context tier (>200k) works
        let (r_new_short, s_new, _) = cat_ll_only
            .resolve_detail("litellm-brand-new", 50_000, None)
            .unwrap();
        let r_new_long = cat_ll_only
            .resolve_rate("litellm-brand-new", 250_000, None)
            .unwrap();
        assert_eq!(s_new, PriceSource::LiteLlmExact);
        assert!((r_new_short.input - 1.0).abs() < 1e-6);
        assert!((r_new_long.input - 2.0).abs() < 1e-6);

        // Native cost breakdown preserves exact total_usd while splitting proportionally
        let native = cat_ll_only.breakdown_from_native_usd(
            "claude-opus-4-6",
            100_000,
            200_000,
            0,
            0,
            20_000,
            None,
            0.42,
        );
        assert!((native.total_usd() - 0.42).abs() < 1e-9);
        assert_eq!(native.unpriced_calls, 0);
        assert!(native.input_usd > 0.0 && native.output_usd > 0.0);

        // CostCalcMode parsing
        assert_eq!(CostCalcMode::parse("auto"), Some(CostCalcMode::Auto));
        assert_eq!(CostCalcMode::parse("calculate"), Some(CostCalcMode::Calculate));
        assert_eq!(CostCalcMode::parse("display"), Some(CostCalcMode::Display));
        assert_eq!(CostCalcMode::parse("unknown"), None);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_2026_expanded_catalog_prefix_ordering_and_long_context_tiers() {
        let cat = PricingCatalog::new(None);
        let d_2026 = NaiveDate::from_ymd_opt(2026, 12, 12);
        let d_2027 = NaiveDate::from_ymd_opt(2027, 1, 15);

        // Short-context (<= 32K) checks for all newly added / refined models
        let cases: &[(&str, &str, ModelRate)] = &[
            // OpenAI GPT-6 family (including effort suffixes & version snapshots)
            ("gpt-6.3-astra", "gpt-6.3-astra", ModelRate::new(8.00, 0.40, 10.00, 40.00)),
            ("gpt-6.3-astra-xhigh", "gpt-6.3-astra", ModelRate::new(8.00, 0.40, 10.00, 40.00)),
            ("gpt-6.2-astra", "gpt-6.3-astra", ModelRate::new(8.00, 0.40, 10.00, 40.00)),
            ("gpt-6-astra", "gpt-6-astra", ModelRate::new(10.00, 1.00, 10.00, 50.00)),
            ("gpt-6.2-sol", "gpt-6.2-sol", ModelRate::new(2.00, 0.10, 2.50, 10.00)),
            ("gpt-6.1-sol-high", "gpt-6.2-sol", ModelRate::new(2.00, 0.10, 2.50, 10.00)),
            ("gpt-6.1-terra", "gpt-6.1-terra", ModelRate::new(1.00, 0.05, 1.25, 5.00)),
            ("gpt-6-luna", "gpt-6-luna", ModelRate::new(0.10, 0.01, 0.125, 0.50)),
            // OpenAI GPT-5.6 / 5.5 / 5.4 sub-variants (must not be shadowed by gpt-5.5 / gpt-5.4 / gpt-5)
            ("gpt-5.6-sol", "gpt-5.6-sol", ModelRate::new(4.00, 0.40, 5.00, 20.00)),
            ("gpt-5.6-terra", "gpt-5.6-terra", ModelRate::new(2.00, 0.20, 2.00, 12.00)),
            ("gpt-5.6-luna", "gpt-5.6-luna", ModelRate::new(0.20, 0.02, 0.20, 1.20)),
            ("gpt-5.5-pro", "gpt-5.5-pro", ModelRate::new(30.00, 30.00, 30.00, 180.00)),
            ("gpt-5.5", "gpt-5.5", ModelRate::new(5.00, 0.50, 5.00, 30.00)),
            ("gpt-5.4-pro", "gpt-5.4-pro", ModelRate::new(30.00, 30.00, 30.00, 180.00)),
            ("gpt-5.4-mini", "gpt-5.4-mini", ModelRate::new(0.75, 0.075, 0.75, 4.50)),
            ("gpt-5.4-nano", "gpt-5.4-nano", ModelRate::new(0.20, 0.02, 0.20, 1.25)),
            ("gpt-5.3-codex-spark", "gpt-5.3-codex", ModelRate::new(1.75, 0.175, 1.75, 14.00)),
            // Google Gemini flash / flash-lite splits (2.5-flash-lite must not be shadowed by 2.5-flash)
            ("gemini-3.6-flash", "gemini-3.8-flash", ModelRate::new(0.75, 0.075, 0.75, 3.75)),
            ("gemini-3.5-flash-lite", "gemini-3.5-flash-lite", ModelRate::new(0.30, 0.03, 0.30, 2.50)),
            ("gemini-3.1-flash-lite", "gemini-3.1-flash-lite", ModelRate::new(0.25, 0.025, 0.25, 1.50)),
            ("gemini-2.5-flash-lite", "gemini-2.5-flash-lite", ModelRate::new(0.10, 0.025, 0.10, 0.40)),
            // Anthropic Claude Opus 4.7 & Fable/Mythos 5.1 (4.7 must not fall through to opus-4 $15/$75)
            ("claude-opus-4-7", "claude-opus-4-7", ModelRate::new(5.00, 0.50, 6.25, 25.00)),
            ("claude-fable-5-1", "claude-fable-5-1", ModelRate::new(10.00, 0.25, 12.50, 50.00)),
            ("claude-mythos-5-1", "claude-fable-5-1", ModelRate::new(10.00, 0.25, 12.50, 50.00)),
            // xAI Grok 4.3 / 4.20 / 4.1-fast / Build (must not be shadowed by grok-4)
            ("grok-4.3", "grok-4.3", ModelRate::new(1.25, 0.20, 1.25, 2.50)),
            ("grok-4.20-reasoning", "grok-4.3", ModelRate::new(1.25, 0.20, 1.25, 2.50)),
            ("grok-4.1-fast", "grok-4.1-fast", ModelRate::new(0.20, 0.02, 0.20, 0.50)),
            ("grok-build-0.1", "grok-build-0.1", ModelRate::new(1.00, 0.20, 1.00, 2.00)),
            // DeepSeek V4.1 / V4 Flash aliases
            ("deepseek-v4.1-flash-1017", "deepseek-flash", ModelRate::new(0.15, 0.003, 0.15, 0.60)),
            ("deepseek-v4-flash", "deepseek-flash", ModelRate::new(0.15, 0.003, 0.15, 0.60)),
            // Alibaba Qwen 4 / 3.7 / 3.6 / 3.5 / Coder-Next (-max preserved on qwen4-max)
            ("qwen4-max", "qwen4-max", ModelRate::new(1.50, 0.075, 1.50, 4.50)),
            ("qwen4-plus", "qwen4-plus", ModelRate::new(0.40, 0.04, 0.40, 1.60)),
            ("qwen3.7-plus", "qwen4-plus", ModelRate::new(0.40, 0.04, 0.40, 1.60)),
            ("qwen3.5-plus", "qwen3.5-plus", ModelRate::new(0.40, 0.04, 0.40, 2.40)),
            ("qwen3-coder-next", "qwen3-coder-next", ModelRate::new(0.50, 0.05, 0.50, 1.20)),
            // Zhipu GLM 5.x (flashx / turbo / 5.1 / 5 must not shadow each other)
            ("glm-5.3-flashx", "glm-5.3-flashx", ModelRate::new(0.37, 0.075, 0.37, 1.25)),
            ("glm-5.2", "glm-5.4", ModelRate::new(1.40, 0.26, 1.40, 4.40)),
            ("glm-5.1", "glm-5.4", ModelRate::new(1.40, 0.26, 1.40, 4.40)),
            ("glm-5-turbo", "glm-5-turbo", ModelRate::new(1.20, 0.24, 1.20, 4.00)),
            ("glm-5", "glm-5", ModelRate::new(1.00, 0.20, 1.00, 3.20)),
            // Moonshot Kimi K3.1 Pro & K2.6 (k3.1 must not be shadowed by k3)
            ("kimi-k3.1-pro", "kimi-k3.1-pro", ModelRate::new(2.00, 0.20, 2.00, 10.00)),
            ("kimi-k2.6", "kimi-k2.7-code", ModelRate::new(0.95, 0.19, 0.95, 4.00)),
            // MiniMax M-series (m3.1-flash must not be shadowed by m3; m2.7 not shadowed by m2)
            ("MiniMax-M4", "minimax-m4", ModelRate::new(0.80, 0.05, 0.80, 3.10)),
            ("MiniMax-M3.1-Flash", "minimax-m3.1-flash", ModelRate::new(0.15, 0.015, 0.15, 0.60)),
            ("MiniMax-M3", "minimax-m3", ModelRate::new(0.30, 0.06, 0.30, 1.20)),
            ("MiniMax-M2.7", "minimax-m2.7", ModelRate::new(0.60, 0.06, 0.60, 1.80)),
            ("MiniMax-M2.5", "minimax-m2.5", ModelRate::new(0.30, 0.03, 0.30, 1.20)),
            // ByteDance Doubao Seed 2.0
            ("doubao-seed-2-0-pro-260215", "doubao-seed-2.0-pro", ModelRate::new(0.45, 0.09, 0.45, 2.25)),
            ("doubao-seed-2-0-code", "doubao-seed-2.0-pro", ModelRate::new(0.45, 0.09, 0.45, 2.25)),
            ("doubao-seed-2-0-lite", "doubao-seed-2.0-lite", ModelRate::new(0.09, 0.018, 0.09, 0.54)),
            ("doubao-seed-2-0-mini", "doubao-seed-2.0-mini", ModelRate::new(0.03, 0.006, 0.03, 0.29)),
        ];

        for &(model, expected_rule, expected_rate) in cases {
            let (rate, src, matched) = cat
                .resolve_detail(model, 20_000, d_2026)
                .unwrap_or_else(|| panic!("expected builtin rate for {model}"));
            assert_eq!(src, PriceSource::Builtin, "source for {model}");
            assert_eq!(matched, expected_rule, "matched rule for {model}");
            assert_eq!(rate, expected_rate, "rate for {model}");
        }

        // Promo cutoff for gemini-3.6-flash (2026 promo vs 2027 standard)
        assert_eq!(
            cat.resolve_rate("gemini-3.6-flash", 20_000, d_2027),
            Some(ModelRate::new(1.50, 0.15, 1.50, 7.50))
        );

        // Long-context tier checks
        assert_eq!(
            cat.resolve_rate("gpt-6.3-astra", 300_000, d_2026),
            Some(ModelRate::new(16.00, 0.80, 20.00, 60.00))
        );
        assert_eq!(
            cat.resolve_rate("gpt-6.2-sol", 300_000, d_2026),
            Some(ModelRate::new(4.00, 0.20, 5.00, 15.00))
        );
        assert_eq!(
            cat.resolve_rate("gpt-5.4", 300_000, d_2026),
            Some(ModelRate::new(5.00, 0.50, 5.00, 22.50))
        );
        assert_eq!(
            cat.resolve_rate("gpt-5.4-pro", 300_000, d_2026),
            Some(ModelRate::new(60.00, 60.00, 60.00, 270.00))
        );
        assert_eq!(
            cat.resolve_rate("grok-4.3", 250_000, d_2026),
            Some(ModelRate::new(2.50, 0.40, 2.50, 5.00))
        );
        assert_eq!(
            cat.resolve_rate("qwen3.5-plus", 300_000, d_2026),
            Some(ModelRate::new(0.50, 0.05, 0.50, 3.00))
        );
        assert_eq!(
            cat.resolve_rate("MiniMax-M3", 600_000, d_2026),
            Some(ModelRate::new(0.60, 0.12, 0.60, 2.40))
        );
        assert_eq!(
            cat.resolve_rate("doubao-seed-2-0-pro", 64_000, d_2026),
            Some(ModelRate::new(0.67, 0.135, 0.67, 3.36))
        );
    }
}
