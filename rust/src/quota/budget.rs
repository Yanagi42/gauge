//! Local USD budget configuration, hot-reloading `budget.json` store, and multi-provider
//! quota/budget threshold alert evaluation.

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use super::antigravity::StatuslineSnapshot;
use super::io::{
    atomic_write_json, default_companion_path, fmt_countdown, regular_file_sig, FileSig,
};
use super::types::{ProviderQuotaSnapshot, QuotaProvenance, QuotaProviderKind};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BudgetConfig {
    pub daily_usd: f64,          // 0 = disabled
    pub weekly_usd: f64,         // 0 = disabled
    pub warn_pct: f64,           // default 70.0
    pub critical_pct: f64,       // default 90.0
    pub quota_warn_rem_pct: f64, // default 20.0 (alert when official quota remaining <= 20%)
    pub quota_crit_rem_pct: f64, // default 10.0
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            daily_usd: 0.0,
            weekly_usd: 0.0,
            warn_pct: 70.0,
            critical_pct: 90.0,
            quota_warn_rem_pct: 20.0,
            quota_crit_rem_pct: 10.0,
        }
    }
}

impl BudgetConfig {
    pub fn has_any_usd_budget(&self) -> bool {
        self.daily_usd > 0.0 || self.weekly_usd > 0.0
    }

    pub fn classify_usage_pct(&self, pct: f64) -> AlertSeverity {
        if pct >= self.critical_pct.max(1.0) {
            AlertSeverity::Critical
        } else if pct >= self.warn_pct.max(1.0) {
            AlertSeverity::Warn
        } else {
            AlertSeverity::Normal
        }
    }

    pub fn classify_quota_remaining(&self, rem_pct: f64) -> AlertSeverity {
        if rem_pct <= self.quota_crit_rem_pct {
            AlertSeverity::Critical
        } else if rem_pct <= self.quota_warn_rem_pct {
            AlertSeverity::Warn
        } else {
            AlertSeverity::Normal
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AlertSeverity {
    Normal = 0,
    Warn = 1,
    Critical = 2,
}

#[derive(Debug, Clone)]
pub struct AlertEvent {
    pub dedup_key: String,
    pub severity: AlertSeverity,
    pub title: String,
    pub message: String,
}

fn push_budget_alerts(
    events: &mut Vec<AlertEvent>,
    cfg: &BudgetConfig,
    today_key: &str,
    today_usd: f64,
    week_key: &str,
    week_usd: f64,
) {
    if cfg.daily_usd > 0.0 {
        let pct = (today_usd / cfg.daily_usd) * 100.0;
        let sev = cfg.classify_usage_pct(pct);
        if sev != AlertSeverity::Normal {
            events.push(AlertEvent {
                dedup_key: format!("day:{}:{:?}", today_key, sev),
                severity: sev,
                title: if sev == AlertSeverity::Critical {
                    "Gauge 今日预算临界".into()
                } else {
                    "Gauge 今日预算预警".into()
                },
                message: format!(
                    "今日估算费用已达 ${:.2} / ${:.2} ({:.0}%)",
                    today_usd, cfg.daily_usd, pct
                ),
            });
        }
    }

    if cfg.weekly_usd > 0.0 {
        let pct = (week_usd / cfg.weekly_usd) * 100.0;
        let sev = cfg.classify_usage_pct(pct);
        if sev != AlertSeverity::Normal {
            events.push(AlertEvent {
                dedup_key: format!("week:{}:{:?}", week_key, sev),
                severity: sev,
                title: if sev == AlertSeverity::Critical {
                    "Gauge 本周预算临界".into()
                } else {
                    "Gauge 本周预算预警".into()
                },
                message: format!(
                    "{} 估算费用已达 ${:.2} / ${:.2} ({:.0}%)",
                    week_key, week_usd, cfg.weekly_usd, pct
                ),
            });
        }
    }
}

fn push_provider_quota_alerts(
    events: &mut Vec<AlertEvent>,
    cfg: &BudgetConfig,
    today_key: &str,
    provider_snap: &ProviderQuotaSnapshot,
    now_utc: DateTime<Utc>,
) {
    if provider_snap.provenance(now_utc) == QuotaProvenance::LocalEstimate {
        return;
    }
    let tag = provider_snap.provider.label_short();
    for b in provider_snap.active_buckets(now_utc) {
        let Some(rem_pct) = b.effective_remaining_pct() else {
            continue;
        };
        let sev = cfg.classify_quota_remaining(rem_pct);
        if sev == AlertSeverity::Normal {
            continue;
        }
        let reset_key = b
            .reset_time_utc
            .map(|t| t.format("%Y%m%d%H").to_string())
            .unwrap_or_else(|| today_key.to_string());
        let rem_t = b
            .live_remaining_secs(provider_snap.captured_at_utc, now_utc)
            .map(fmt_countdown)
            .unwrap_or_else(|| "-".into());
        let message = if b.is_projected() {
            let off_pct = b.remaining_pct().unwrap_or(rem_pct);
            format!(
                "{} 推演剩 {:.0}%（官方锚点 {:.0}%）· 重置倒计时 {}",
                b.label, rem_pct, off_pct, rem_t
            )
        } else {
            format!("{} 剩余 {:.0}% · 重置倒计时 {}", b.label, rem_pct, rem_t)
        };
        // Preserve legacy Antigravity dedup key format (`quota:{id}:{reset}:{sev}`).
        let dedup_key = if provider_snap.provider == QuotaProviderKind::Antigravity {
            format!("quota:{}:{}:{:?}", b.id, reset_key, sev)
        } else {
            format!(
                "quota:{}:{}:{}:{:?}",
                provider_snap.provider.as_str(),
                b.id,
                reset_key,
                sev
            )
        };
        let title_prefix = if b
            .label
            .to_ascii_lowercase()
            .starts_with(&tag.to_ascii_lowercase())
        {
            b.label.clone()
        } else {
            format!("{tag} {}", b.label)
        };
        events.push(AlertEvent {
            dedup_key,
            severity: sev,
            title: if sev == AlertSeverity::Critical {
                format!("{title_prefix} 额度即将耗尽")
            } else {
                format!("{title_prefix} 额度偏低")
            },
            message,
        });
    }
}

/// Evaluates daily/weekly USD budgets plus an optional Antigravity `StatuslineSnapshot`.
pub fn evaluate_alerts(
    cfg: &BudgetConfig,
    today_key: &str,
    today_usd: f64,
    week_key: &str,
    week_usd: f64,
    statusline: Option<&StatuslineSnapshot>,
    now_utc: DateTime<Utc>,
) -> Vec<AlertEvent> {
    let mut events = Vec::new();
    push_budget_alerts(&mut events, cfg, today_key, today_usd, week_key, week_usd);
    if let Some(sl) = statusline {
        let snap = sl.to_provider_snapshot();
        push_provider_quota_alerts(&mut events, cfg, today_key, &snap, now_utc);
    }
    events
}

/// Evaluates daily/weekly USD budgets plus all available multi-provider official quota snapshots
/// (Antigravity `/statusline`, Codex `rate_limits`, and future providers).
pub fn evaluate_alerts_for_providers(
    cfg: &BudgetConfig,
    today_key: &str,
    today_usd: f64,
    week_key: &str,
    week_usd: f64,
    providers: &[ProviderQuotaSnapshot],
    now_utc: DateTime<Utc>,
) -> Vec<AlertEvent> {
    let mut events = Vec::new();
    push_budget_alerts(&mut events, cfg, today_key, today_usd, week_key, week_usd);
    for provider_snap in providers {
        push_provider_quota_alerts(&mut events, cfg, today_key, provider_snap, now_utc);
    }
    events
}

pub struct BudgetStore {
    path: Option<PathBuf>,
    sig: Option<FileSig>,
    config: BudgetConfig,
}

impl BudgetStore {
    pub fn new(path: Option<PathBuf>) -> Self {
        let mut s = Self {
            path,
            sig: None,
            config: BudgetConfig::default(),
        };
        s.refresh();
        s
    }

    pub fn default_path() -> Option<PathBuf> {
        default_companion_path("budget.json")
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn config(&self) -> BudgetConfig {
        self.config
    }

    pub fn refresh(&mut self) -> bool {
        let Some(path) = self.path.as_deref() else {
            return false;
        };
        let sig = regular_file_sig(path);
        if sig == self.sig {
            return false;
        }
        self.sig = sig;
        match sig {
            None => {
                let changed = self.config != BudgetConfig::default();
                self.config = BudgetConfig::default();
                changed
            }
            Some(_) => {
                if let Ok(mut f) = File::open(path) {
                    let mut text = String::new();
                    if f.read_to_string(&mut text).is_ok() {
                        if let Some(parsed) = parse_budget_json(&text) {
                            let changed = self.config != parsed;
                            self.config = parsed;
                            return changed;
                        }
                    }
                }
                false
            }
        }
    }

    pub fn save(&mut self, cfg: BudgetConfig) -> Result<(), String> {
        let path = self
            .path
            .clone()
            .ok_or_else(|| "未配置 budget.json 路径".to_string())?;
        let warn_pct = cfg.warn_pct.clamp(1.0, 500.0);
        let critical_pct = cfg.critical_pct.clamp(warn_pct, 500.0);
        let quota_warn_rem_pct = cfg.quota_warn_rem_pct.clamp(1.0, 95.0);
        let quota_crit_rem_pct = cfg.quota_crit_rem_pct.clamp(0.0, quota_warn_rem_pct);
        let saved_cfg = BudgetConfig {
            daily_usd: (cfg.daily_usd.max(0.0) * 100.0).round() / 100.0,
            weekly_usd: (cfg.weekly_usd.max(0.0) * 100.0).round() / 100.0,
            warn_pct,
            critical_pct,
            quota_warn_rem_pct,
            quota_crit_rem_pct,
        };
        let val = json!({
            "daily_usd": saved_cfg.daily_usd,
            "weekly_usd": saved_cfg.weekly_usd,
            "warn_pct": saved_cfg.warn_pct,
            "critical_pct": saved_cfg.critical_pct,
            "quota_warn_rem_pct": saved_cfg.quota_warn_rem_pct,
            "quota_crit_rem_pct": saved_cfg.quota_crit_rem_pct,
        });
        let text = serde_json::to_string_pretty(&val).map_err(|e| format!("序列化失败: {e}"))?;
        atomic_write_json(&path, &format!("{text}\n"))?;
        self.config = saved_cfg;
        self.sig = regular_file_sig(&path);
        Ok(())
    }
}

pub fn parse_budget_json(text: &str) -> Option<BudgetConfig> {
    let val: Value = serde_json::from_str(text).ok()?;
    let obj = val.as_object()?;
    let mut cfg = BudgetConfig::default();
    let get_nonneg = |k: &str| {
        obj.get(k)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
    };
    if let Some(v) = get_nonneg("daily_usd") {
        cfg.daily_usd = v;
    }
    if let Some(v) = get_nonneg("weekly_usd") {
        cfg.weekly_usd = v;
    }
    if let Some(v) = get_nonneg("warn_pct") {
        cfg.warn_pct = v.clamp(1.0, 500.0);
    }
    if let Some(v) = get_nonneg("critical_pct") {
        cfg.critical_pct = v.clamp(cfg.warn_pct, 500.0);
    }
    if let Some(v) = get_nonneg("quota_warn_rem_pct") {
        cfg.quota_warn_rem_pct = v.clamp(1.0, 95.0);
    }
    if let Some(v) = get_nonneg("quota_crit_rem_pct") {
        cfg.quota_crit_rem_pct = v.clamp(0.0, cfg.quota_warn_rem_pct);
    }
    Some(cfg)
}
