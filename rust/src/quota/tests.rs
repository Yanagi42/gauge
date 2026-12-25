use super::*;
use super::calibration::refine_pct_per_usd;
use super::types::MAX_LONG_WINDOW_PCT_PER_USD;
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

#[test]
fn test_budget_json_ignores_legacy_block_5h_usd() {
    let legacy = r#"{
        "block_5h_usd": 15.0,
        "daily_usd": 30.0,
        "weekly_usd": 120.0,
        "warn_pct": 75.0,
        "critical_pct": 95.0,
        "quota_warn_rem_pct": 25.0,
        "quota_crit_rem_pct": 12.0
    }"#;
    let cfg = parse_budget_json(legacy).expect("legacy budget.json should still parse");
    assert!((cfg.daily_usd - 30.0).abs() < 1e-9);
    assert!((cfg.weekly_usd - 120.0).abs() < 1e-9);
    assert!((cfg.warn_pct - 75.0).abs() < 1e-9);
    assert!((cfg.critical_pct - 95.0).abs() < 1e-9);
    assert!((cfg.quota_warn_rem_pct - 25.0).abs() < 1e-9);
    assert!((cfg.quota_crit_rem_pct - 12.0).abs() < 1e-9);
    assert!(cfg.has_any_usd_budget());
}

#[test]
fn test_official_statusline_parsing_and_alerts() {
    let now = DateTime::parse_from_rfc3339("2026-11-23T02:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let raw = r#"{
        "plan_tier": "Pro",
        "agent_state": "working",
        "model": { "display_name": "Gemini 4 Neon (XHigh)" },
        "context_window": { "used_percentage": 24.5, "context_window_size": 1048576 },
        "cost": { "total_usd": 1.25 },
        "quota": {
            "gemini-weekly": {
                "remaining_fraction": 0.85,
                "reset_time": "2026-11-28T02:00:00Z",
                "reset_in_seconds": 432000
            },
            "claude-5h": {
                "remaining_fraction": 0.08,
                "reset_time": "2026-11-23T04:00:00Z",
                "reset_in_seconds": 7200
            }
        }
    }"#;
    let snap = parse_statusline_payload(raw, now).expect("valid payload");
    assert_eq!(snap.provenance(now), QuotaProvenance::OfficialLive);
    assert_eq!(snap.plan_tier, "Pro");
    assert_eq!(snap.buckets.len(), 2);
    // Tightest bucket comes first (claude-5h @ 8% remaining)
    assert_eq!(snap.buckets[0].id, "claude-5h");
    assert_eq!(snap.buckets[0].label, "Claude 5h");
    assert!((snap.buckets[0].remaining_pct().unwrap() - 8.0).abs() < 0.01);
    // 3h elapsed out of 5h = 60% time, 92% used -> pace delta +32%
    let delta = snap.buckets[0].pace_delta_pct(now, now).unwrap();
    assert!((delta - 32.0).abs() < 0.5);

    let cfg = BudgetConfig {
        daily_usd: 10.0,
        ..Default::default()
    };
    let alerts = evaluate_alerts(&cfg, "2026-11-23", 7.5, "2026-W48", 7.5, Some(&snap), now);
    assert_eq!(alerts.len(), 2);
    assert!(alerts.iter().any(|a| a.dedup_key == "day:2026-11-23:Warn"));
    assert!(alerts
        .iter()
        .any(|a| a.dedup_key.starts_with("quota:claude-5h:") && a.severity == AlertSeverity::Critical));
}

#[test]
fn test_statusline_config_and_safe_cli_install_uninstall() {
    let base = std::env::temp_dir().join(format!("gauge_sl_installer_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let cli_dir = base.join("antigravity-cli");
    fs::create_dir_all(&cli_dir).unwrap();
    let settings = cli_dir.join("settings.json");
    let exe_a = base.join("agy-statusline.exe");
    let exe_b = base.join("moved").join("agy-statusline.exe");

    // 1) App-local statusline_config.json roundtrip
    let cfg_path = base.join("statusline_config.json");
    assert_eq!(load_statusline_config(&cfg_path), StatuslineConfig::default());
    let custom_cfg = StatuslineConfig {
        style: StatuslineStyle::Bar,
        show_tps: true,
        show_cache_hit: false,
        show_today: false,
        use_color: true,
    };
    save_statusline_config(&cfg_path, &custom_cfg).unwrap();
    assert_eq!(load_statusline_config(&cfg_path), custom_cfg);

    // 2) Existing settings.json with unrelated keys + no statusLine -> installs cleanly + backup
    fs::write(&settings, "{\n  \"theme\": \"dark\",\n  \"telemetry\": false\n}\n").unwrap();
    assert_eq!(
        inspect_cli_statusline_at(&settings, &exe_a),
        CliStatuslineStatus::NotConfigured
    );
    let out1 = install_cli_statusline_at(&settings, &exe_a, false).unwrap();
    assert!(!out1.already_current);
    assert!(!out1.replaced_third_party);
    assert!(out1.backup_path.as_deref().is_some_and(Path::exists));
    assert!(matches!(
        inspect_cli_statusline_at(&settings, &exe_a),
        CliStatuslineStatus::ManagedCurrent { .. }
    ));
    let body = fs::read_to_string(&settings).unwrap();
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["theme"], "dark");
    assert_eq!(parsed["telemetry"], false);
    assert_eq!(parsed["statusLine"]["stack_with_default"], false);

    // 3) Idempotent re-install reports already_current
    let out2 = install_cli_statusline_at(&settings, &exe_a, false).unwrap();
    assert!(out2.already_current);

    // 4) Moved executable path is detected as ManagedOtherPath and updated cleanly
    assert!(matches!(
        inspect_cli_statusline_at(&settings, &exe_b),
        CliStatuslineStatus::ManagedOtherPath { .. }
    ));
    let out3 = install_cli_statusline_at(&settings, &exe_b, false).unwrap();
    assert!(!out3.already_current);
    assert!(matches!(
        inspect_cli_statusline_at(&settings, &exe_b),
        CliStatuslineStatus::ManagedCurrent { .. }
    ));

    // 5) Safe uninstall removes only Gauge statusLine, keeps other keys
    assert!(uninstall_cli_statusline_at(&settings).unwrap());
    assert_eq!(
        inspect_cli_statusline_at(&settings, &exe_b),
        CliStatuslineStatus::NotConfigured
    );
    let after_rm: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(after_rm["theme"], "dark");
    assert!(after_rm.get("statusLine").is_none());

    // 6) Third-party statusLine is protected from overwrite and uninstall unless forced
    fs::write(
        &settings,
        r#"{"theme":"dark","statusLine":{"type":"command","command":"node custom-bar.mjs"}}"#,
    )
    .unwrap();
    assert!(matches!(
        inspect_cli_statusline_at(&settings, &exe_a),
        CliStatuslineStatus::ThirdParty { .. }
    ));
    assert!(install_cli_statusline_at(&settings, &exe_a, false).is_err());
    assert!(uninstall_cli_statusline_at(&settings).is_err());

    // Explicit force_replace succeeds with backup
    let forced = install_cli_statusline_at(&settings, &exe_a, true).unwrap();
    assert!(forced.replaced_third_party);
    assert!(matches!(
        inspect_cli_statusline_at(&settings, &exe_a),
        CliStatuslineStatus::ManagedCurrent { .. }
    ));

    // 7) Windows cmd /c safety: generated command & snippet never embed double quotes,
    //    and legacy quoted commands are flagged as ManagedOtherPath and auto-repaired.
    let cmd_val = format_statusline_command_value(&exe_a);
    assert!(
        !cmd_val.contains('"'),
        "command must avoid quotes on Windows: {cmd_val}"
    );
    let snippet = format_statusline_settings_snippet(&exe_a);
    let snip_val: Value = serde_json::from_str(&snippet).unwrap();
    let snip_cmd = snip_val["statusLine"]["command"].as_str().unwrap();
    assert!(
        !snip_cmd.contains('"'),
        "snippet command must avoid embedded quotes: {snip_cmd}"
    );

    let legacy_quoted = format!("\"{}\"", exe_a.display());
    fs::write(
        &settings,
        serde_json::to_string_pretty(&json!({
            "statusLine": {
                "type": "command",
                "command": legacy_quoted,
                "stack_with_default": false
            }
        }))
        .unwrap(),
    )
    .unwrap();
    if cfg!(windows) {
        assert!(matches!(
            inspect_cli_statusline_at(&settings, &exe_a),
            CliStatuslineStatus::ManagedOtherPath { .. }
        ));
        let repaired = install_cli_statusline_at(&settings, &exe_a, false).unwrap();
        assert!(!repaired.already_current);
        let after_fix: Value =
            serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        assert!(!after_fix["statusLine"]["command"]
            .as_str()
            .unwrap()
            .contains('"'));
        assert!(matches!(
            inspect_cli_statusline_at(&settings, &exe_a),
            CliStatuslineStatus::ManagedCurrent { .. }
        ));
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn test_merge_statusline_quota_cross_session_and_window_rollover() {
    let now = DateTime::parse_from_rfc3339("2026-11-29T16:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let reset_cur = now + Duration::seconds(7200);
    let reset_old = now - Duration::seconds(600);
    let reset_new = now + Duration::seconds(18000);
    let epoch_zero = DateTime::parse_from_rfc3339("1970-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let make_bucket = |id: &str, rem: f64, reset: Option<DateTime<Utc>>| QuotaBucket {
        id: id.to_string(),
        label: friendly_bucket_label(id),
        remaining_fraction: Some(rem),
        remaining_amount: None,
        reset_time_utc: reset,
        reset_in_seconds: reset.map(|r| (r - now).num_seconds().max(0)),
        window_seconds: None,
        disabled: false,
        observed_at_utc: None,
        anchor_day_key: None,
        anchor_day_units: None,
        pct_per_usd: None,
        calib_samples: 0,
        calib_ref_fraction: None,
        calib_ref_day_key: None,
        calib_ref_day_units: None,
        projected_remaining_fraction: None,
        delta_units_since_anchor: 0.0,
        rebound_since_utc: None,
        rebound_count: 0,
    };

    let existing_b = StatuslineSnapshot {
        captured_at_utc: now - Duration::seconds(20),
        plan_tier: "Google AI Pro".into(),
        model_display: "Claude Opus".into(),
        agent_state: "idle".into(),
        context_used_pct: Some(55.0),
        context_window_size: Some(200_000),
        official_cost_usd: None,
        buckets: vec![
            make_bucket("gemini-5h", 0.60, Some(reset_cur)),
            make_bucket("3p-5h", 0.92, Some(reset_cur)),
        ],
    };
    let incoming_a = StatuslineSnapshot {
        captured_at_utc: now,
        plan_tier: "Google AI Pro".into(),
        model_display: "Gemini 4 Neon".into(),
        agent_state: "working".into(),
        context_used_pct: Some(22.0),
        context_window_size: Some(1_048_576),
        official_cost_usd: None,
        buckets: vec![
            make_bucket("gemini-5h", 0.74, Some(reset_cur + Duration::seconds(10))),
            make_bucket("3p-5h", 1.0, Some(epoch_zero)),
        ],
    };
    let merged = merge_statusline_quota(&incoming_a, &existing_b);
    assert_eq!(merged.model_display, "Gemini 4 Neon");
    assert_eq!(merged.context_used_pct, Some(22.0));
    assert!((merged.buckets[0].remaining_fraction.unwrap() - 0.60).abs() < 1e-6);
    assert!((merged.buckets[1].remaining_fraction.unwrap() - 0.92).abs() < 1e-6);
    assert_eq!(merged.buckets[1].reset_time_utc, Some(reset_cur));

    let existing_expired = StatuslineSnapshot {
        captured_at_utc: now - Duration::seconds(120),
        plan_tier: "Google AI Pro".into(),
        model_display: "Gemini 4 Neon".into(),
        agent_state: "idle".into(),
        context_used_pct: Some(10.0),
        context_window_size: None,
        official_cost_usd: None,
        buckets: vec![make_bucket("gemini-5h", 0.12, Some(reset_old))],
    };
    let incoming_fresh = StatuslineSnapshot {
        captured_at_utc: now,
        plan_tier: "Google AI Pro".into(),
        model_display: "Gemini 4 Neon".into(),
        agent_state: "idle".into(),
        context_used_pct: Some(10.0),
        context_window_size: None,
        official_cost_usd: None,
        buckets: vec![make_bucket("gemini-5h", 1.0, Some(reset_new))],
    };
    let after_rollover = merge_statusline_quota(&incoming_fresh, &existing_expired);
    assert!((after_rollover.buckets[0].remaining_fraction.unwrap() - 1.0).abs() < 1e-6);
    assert_eq!(after_rollover.buckets[0].reset_time_utc, Some(reset_new));

    let mut other_plan = incoming_a.clone();
    other_plan.plan_tier = "Google AI Ultra".into();
    let no_mix = merge_statusline_quota(&other_plan, &existing_b);
    assert!((no_mix.buckets[0].remaining_fraction.unwrap() - 0.74).abs() < 1e-6);

    let mut startup_empty = incoming_a.clone();
    startup_empty.buckets.clear();
    let inherited = merge_statusline_quota(&startup_empty, &existing_b);
    assert_eq!(inherited.buckets.len(), 2);
    assert_eq!(inherited.captured_at_utc, existing_b.captured_at_utc);
}

#[test]
fn test_anchor_preservation_online_calibration_projection_and_persistence() {
    let t0 = DateTime::parse_from_rfc3339("2026-12-01T09:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let reset_cur = t0 + Duration::hours(3);
    let reset_next = t0 + Duration::hours(8);

    let make_snap = |ts: DateTime<Utc>, rem: f64, reset: DateTime<Utc>, plan: &str| {
        StatuslineSnapshot {
            captured_at_utc: ts,
            plan_tier: plan.to_string(),
            model_display: "Gemini 4 Neon (XHigh)".to_string(),
            agent_state: "working".to_string(),
            context_used_pct: Some(25.0),
            context_window_size: Some(1_048_576),
            official_cost_usd: None,
            buckets: vec![QuotaBucket {
                id: "gemini-5h".to_string(),
                label: friendly_bucket_label("gemini-5h"),
                remaining_fraction: Some(rem),
                remaining_amount: None,
                reset_time_utc: Some(reset),
                reset_in_seconds: Some((reset - ts).num_seconds().max(0)),
                window_seconds: None,
                disabled: false,
                observed_at_utc: None,
                anchor_day_key: None,
                anchor_day_units: None,
                pct_per_usd: None,
                calib_samples: 0,
                calib_ref_fraction: None,
                calib_ref_day_key: None,
                calib_ref_day_units: None,
                projected_remaining_fraction: None,
                delta_units_since_anchor: 0.0,
                rebound_since_utc: None,
                rebound_count: 0,
            }],
        }
    };

    let burn_t0 = QuotaBurnContext {
        today_key: "2026-12-01".into(),
        today_start_utc: None,
        today_burn: QuotaFamilyBurn {
            gemini: 20.0,
            third_party: 0.0,
            argon: 0.0,
        },
        since_day_burn: Vec::new(),
        window_burn_by_bucket: vec![("gemini-5h".into(), 10.0)],
    };
    let s0 = merge_statusline_quota_with_burn(
        &make_snap(t0, 0.60, reset_cur, "Google AI Pro"),
        None,
        Some(&burn_t0),
    );
    assert_eq!(s0.buckets[0].observed_at_utc, Some(t0));
    assert_eq!(s0.buckets[0].anchor_day_key.as_deref(), Some("2026-12-01"));
    assert!((s0.buckets[0].anchor_day_units.unwrap() - 20.0).abs() < 1e-6);
    assert!((s0.buckets[0].pct_per_usd.unwrap() - 4.0).abs() < 1e-6);

    let t1 = t0 + Duration::minutes(5);
    let burn_t1 = QuotaBurnContext {
        today_key: "2026-12-01".into(),
        today_start_utc: None,
        today_burn: QuotaFamilyBurn {
            gemini: 22.5,
            third_party: 0.0,
            argon: 0.0,
        },
        since_day_burn: Vec::new(),
        window_burn_by_bucket: Vec::new(),
    };
    let mut s1 = merge_statusline_quota_with_burn(
        &make_snap(t1, 0.60, reset_cur, "Google AI Pro"),
        Some(&s0),
        Some(&burn_t1),
    );
    assert_eq!(s1.buckets[0].observed_at_utc, Some(t0));
    assert!((s1.buckets[0].anchor_day_units.unwrap() - 20.0).abs() < 1e-6);
    s1.apply_local_projection(|day, fam| burn_t1.query_since_day(day, fam), t1);
    assert!(s1.buckets[0].is_projected());
    assert_eq!(s1.provenance(t1), QuotaProvenance::OfficialProjected);
    assert!((s1.buckets[0].remaining_pct().unwrap() - 60.0).abs() < 1e-6);
    assert!((s1.buckets[0].effective_remaining_pct().unwrap() - 50.0).abs() < 0.05);

    let tmp_state =
        std::env::temp_dir().join(format!("gauge_quota_anchor_rt_{}.json", std::process::id()));
    save_statusline_state(&tmp_state, &s1).unwrap();
    let reloaded = load_statusline_state(&tmp_state).expect("reload state");
    let _ = fs::remove_file(&tmp_state);
    assert!((reloaded.buckets[0].remaining_pct().unwrap() - 60.0).abs() < 1e-4);
    assert!(!reloaded.buckets[0].is_projected());
    assert_eq!(reloaded.buckets[0].observed_at_utc, Some(t0));
    assert_eq!(
        reloaded.buckets[0].anchor_day_key.as_deref(),
        Some("2026-12-01")
    );
    assert!((reloaded.buckets[0].anchor_day_units.unwrap() - 20.0).abs() < 1e-4);
    assert!((reloaded.buckets[0].pct_per_usd.unwrap() - 4.0).abs() < 1e-4);

    let t2 = t0 + Duration::minutes(7);
    let mut s2 = merge_statusline_quota_with_burn(
        &make_snap(t2, 0.48, reset_cur, "Google AI Pro"),
        Some(&reloaded),
        Some(&burn_t1),
    );
    assert_eq!(s2.buckets[0].observed_at_utc, Some(t2));
    assert!((s2.buckets[0].anchor_day_units.unwrap() - 22.5).abs() < 1e-6);
    assert_eq!(s2.buckets[0].calib_samples, 1);
    assert!((s2.buckets[0].pct_per_usd.unwrap() - 4.36).abs() < 1e-4);
    s2.apply_local_projection(|day, fam| burn_t1.query_since_day(day, fam), t2);
    assert!(!s2.buckets[0].is_projected());
    assert_eq!(s2.provenance(t2), QuotaProvenance::OfficialLive);

    let t3 = t2 + Duration::minutes(20);
    let burn_midnight = QuotaBurnContext {
        today_key: "2026-12-02".into(),
        today_start_utc: None,
        today_burn: QuotaFamilyBurn {
            gemini: 1.5,
            third_party: 0.0,
            argon: 0.0,
        },
        since_day_burn: vec![(
            "2026-12-01".into(),
            QuotaFamilyBurn {
                gemini: 24.5,
                third_party: 0.0,
                argon: 0.0,
            },
        )],
        window_burn_by_bucket: Vec::new(),
    };
    let mut s3 = merge_statusline_quota_with_burn(
        &make_snap(t3, 0.48, reset_cur, "Google AI Pro"),
        Some(&s2),
        Some(&burn_midnight),
    );
    s3.apply_local_projection(|day, fam| burn_midnight.query_since_day(day, fam), t3);
    assert!(s3.buckets[0].is_projected());
    assert!((s3.buckets[0].effective_remaining_pct().unwrap() - 39.28).abs() < 0.05);

    let t4 = reset_cur + Duration::minutes(5);
    let rolled = merge_statusline_quota_with_burn(
        &make_snap(t4, 1.0, reset_next, "Google AI Pro"),
        Some(&s2),
        Some(&burn_midnight),
    );
    assert!((rolled.buckets[0].pct_per_usd.unwrap() - 4.36).abs() < 1e-4);
    assert_eq!(rolled.buckets[0].calib_samples, 1);

    let switched_plan = merge_statusline_quota_with_burn(
        &make_snap(t4, 1.0, reset_next, "Google AI Ultra"),
        Some(&s2),
        Some(&burn_midnight),
    );
    assert!(switched_plan.buckets[0].pct_per_usd.is_none());
}

#[test]
fn test_primary_bucket_selection_and_projected_alerts() {
    let now = DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let snap = StatuslineSnapshot {
        captured_at_utc: now,
        plan_tier: "Google AI Pro".into(),
        model_display: "Gemini 4 Neon (XHigh)".into(),
        agent_state: "working".into(),
        context_used_pct: Some(20.0),
        context_window_size: Some(1_048_576),
        official_cost_usd: None,
        buckets: vec![
            QuotaBucket {
                id: "3p-weekly".into(),
                label: friendly_bucket_label("3p-weekly"),
                remaining_fraction: Some(0.0),
                remaining_amount: None,
                reset_time_utc: Some(now + Duration::days(3)),
                reset_in_seconds: Some(3 * 86_400),
                window_seconds: None,
                disabled: false,
                observed_at_utc: Some(now - Duration::hours(2)),
                anchor_day_key: None,
                anchor_day_units: None,
                pct_per_usd: None,
                calib_samples: 0,
                calib_ref_fraction: None,
                calib_ref_day_key: None,
                calib_ref_day_units: None,
                projected_remaining_fraction: None,
                delta_units_since_anchor: 0.0,
                rebound_since_utc: None,
                rebound_count: 0,
            },
            QuotaBucket {
                id: "gemini-5h".into(),
                label: friendly_bucket_label("gemini-5h"),
                remaining_fraction: Some(0.28),
                remaining_amount: None,
                reset_time_utc: Some(now + Duration::hours(3)),
                reset_in_seconds: Some(3 * 3600),
                window_seconds: None,
                disabled: false,
                observed_at_utc: Some(now - Duration::minutes(6)),
                anchor_day_key: Some("2026-12-01".into()),
                anchor_day_units: Some(10.0),
                pct_per_usd: Some(4.0),
                calib_samples: 2,
                calib_ref_fraction: Some(0.28),
                calib_ref_day_key: Some("2026-12-01".into()),
                calib_ref_day_units: Some(10.0),
                projected_remaining_fraction: Some(0.18),
                delta_units_since_anchor: 2.5,
                rebound_since_utc: None,
                rebound_count: 0,
            },
        ],
    };

    assert_eq!(snap.buckets[0].label, "3P 7d");
    let primary = snap.primary_bucket(Some("gemini-4-neon-xhigh")).unwrap();
    assert_eq!(primary.id, "gemini-5h");
    assert!((primary.effective_remaining_pct().unwrap() - 18.0).abs() < 1e-6);

    let ordered = snap.prioritized_active_buckets(Some("gemini-4-neon-xhigh"));
    assert_eq!(ordered[0].id, "gemini-5h");
    assert_eq!(ordered[1].id, "3p-weekly");

    let cfg = BudgetConfig::default();
    let alerts = evaluate_alerts(&cfg, "2026-12-01", 0.0, "2026-W49", 0.0, Some(&snap), now);
    let g_alert = alerts
        .iter()
        .find(|a| a.dedup_key.starts_with("quota:gemini-5h:"))
        .expect("projected gemini-5h warn alert");
    assert_eq!(g_alert.severity, AlertSeverity::Warn);
    assert!(g_alert.message.contains("推演剩 18%"));
    assert!(g_alert.message.contains("官方锚点 28%"));
}

#[test]
fn test_weekly_batch_settlement_preserves_calib_ref_and_prevents_slope_inflation() {
    let t0 = DateTime::parse_from_rfc3339("2026-12-03T16:12:25Z")
        .unwrap()
        .with_timezone(&Utc);
    let reset_wk = DateTime::parse_from_rfc3339("2026-12-09T15:47:54Z")
        .unwrap()
        .with_timezone(&Utc);
    let today_start = DateTime::parse_from_rfc3339("2026-12-03T16:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    let make_wk = |ts: DateTime<Utc>, rem: f64| StatuslineSnapshot {
        captured_at_utc: ts,
        plan_tier: "Google AI Ultra".into(),
        model_display: "Gemini 4 Neon (XHigh)".into(),
        agent_state: "working".into(),
        context_used_pct: Some(10.0),
        context_window_size: Some(1_048_576),
        official_cost_usd: None,
        buckets: vec![QuotaBucket {
            id: "gemini-weekly".into(),
            label: friendly_bucket_label("gemini-weekly"),
            remaining_fraction: Some(rem),
            remaining_amount: None,
            reset_time_utc: Some(reset_wk),
            reset_in_seconds: Some((reset_wk - ts).num_seconds().max(0)),
            window_seconds: None,
            disabled: false,
            observed_at_utc: None,
            anchor_day_key: None,
            anchor_day_units: None,
            pct_per_usd: None,
            calib_samples: 0,
            calib_ref_fraction: None,
            calib_ref_day_key: None,
            calib_ref_day_units: None,
            projected_remaining_fraction: None,
            delta_units_since_anchor: 0.0,
            rebound_since_utc: None,
            rebound_count: 0,
        }],
    };

    let burn_at = |units: f64| QuotaBurnContext {
        today_key: "2026-12-04".into(),
        today_start_utc: Some(today_start),
        today_burn: QuotaFamilyBurn {
            gemini: units,
            third_party: 0.0,
            argon: 0.0,
        },
        since_day_burn: Vec::new(),
        window_burn_by_bucket: Vec::new(),
    };

    let s0 = merge_statusline_quota_with_burn(&make_wk(t0, 0.8430), None, Some(&burn_at(11.60)));
    assert!((s0.buckets[0].calib_ref_fraction.unwrap() - 0.8430).abs() < 1e-6);
    assert!((s0.buckets[0].calib_ref_day_units.unwrap() - 11.60).abs() < 1e-6);

    let t1 = t0 + Duration::minutes(15);
    let s1 = merge_statusline_quota_with_burn(&make_wk(t1, 0.8409), Some(&s0), Some(&burn_at(38.55)));
    assert!(s1.buckets[0].pct_per_usd.is_none());
    assert_eq!(s1.buckets[0].calib_samples, 0);
    assert!((s1.buckets[0].anchor_day_units.unwrap() - 38.55).abs() < 1e-6);
    assert!((s1.buckets[0].calib_ref_fraction.unwrap() - 0.8430).abs() < 1e-6);
    assert!((s1.buckets[0].calib_ref_day_units.unwrap() - 11.60).abs() < 1e-6);

    let tmp = std::env::temp_dir().join(format!("gauge_calib_ref_rt_{}.json", std::process::id()));
    save_statusline_state(&tmp, &s1).unwrap();
    let s1_reloaded = load_statusline_state(&tmp).expect("reload calib_ref");
    let _ = fs::remove_file(&tmp);
    assert!((s1_reloaded.buckets[0].calib_ref_fraction.unwrap() - 0.8430).abs() < 1e-4);
    assert!((s1_reloaded.buckets[0].calib_ref_day_units.unwrap() - 11.60).abs() < 1e-4);

    let t2 = t1 + Duration::seconds(92);
    let s2 = merge_statusline_quota_with_burn(
        &make_wk(t2, 0.8341),
        Some(&s1_reloaded),
        Some(&burn_at(43.20)),
    );
    assert!(s2.buckets[0].pct_per_usd.is_none());
    assert!((s2.buckets[0].calib_ref_fraction.unwrap() - 0.8430).abs() < 1e-4);

    let t3 = t2 + Duration::minutes(3);
    let mut s3 =
        merge_statusline_quota_with_burn(&make_wk(t3, 0.8320), Some(&s2), Some(&burn_at(48.20)));
    let rate = s3.buckets[0].pct_per_usd.expect("weekly calibrated");
    assert!(
        (rate - (1.10 / 36.60)).abs() < 0.002,
        "expected ~0.030, got {rate}"
    );
    assert_eq!(s3.buckets[0].calib_samples, 1);
    assert!((s3.buckets[0].calib_ref_fraction.unwrap() - 0.8320).abs() < 1e-6);
    assert!((s3.buckets[0].calib_ref_day_units.unwrap() - 48.20).abs() < 1e-6);

    s3.apply_local_projection(|day, fam| burn_at(88.20).query_since_day(day, fam), t3);
    assert!(!s3.buckets[0].is_projected());
}

#[test]
fn test_dormant_terminal_cannot_rollback_same_window_after_stale_gap() {
    let t_night = DateTime::parse_from_rfc3339("2026-12-03T18:27:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let t_morning = t_night + Duration::hours(8);
    let reset_wk = DateTime::parse_from_rfc3339("2026-12-09T15:47:54Z")
        .unwrap()
        .with_timezone(&Utc);
    let reset_5h_expired = t_night - Duration::hours(1);
    let reset_5h_active = t_morning + Duration::hours(2);

    let make_b = |id: &str, rem: f64, reset: DateTime<Utc>| QuotaBucket {
        id: id.into(),
        label: friendly_bucket_label(id),
        remaining_fraction: Some(rem),
        remaining_amount: None,
        reset_time_utc: Some(reset),
        reset_in_seconds: Some((reset - t_morning).num_seconds().max(0)),
        window_seconds: None,
        disabled: false,
        observed_at_utc: Some(t_night),
        anchor_day_key: Some("2026-12-04".into()),
        anchor_day_units: Some(168.0),
        pct_per_usd: Some(0.05),
        calib_samples: 5,
        calib_ref_fraction: Some(rem),
        calib_ref_day_key: Some("2026-12-04".into()),
        calib_ref_day_units: Some(168.0),
        projected_remaining_fraction: None,
        delta_units_since_anchor: 0.0,
        rebound_since_utc: None,
        rebound_count: 0,
    };

    let existing = StatuslineSnapshot {
        captured_at_utc: t_night,
        plan_tier: "Google AI Ultra".into(),
        model_display: "Gemini 4 Neon (XHigh)".into(),
        agent_state: "idle".into(),
        context_used_pct: Some(20.0),
        context_window_size: Some(1_048_576),
        official_cost_usd: None,
        buckets: vec![
            make_b("gemini-weekly", 0.77, reset_wk),
            make_b("gemini-5h", 0.91, reset_5h_active),
        ],
    };
    let dormant_incoming = StatuslineSnapshot {
        captured_at_utc: t_morning,
        plan_tier: "Google AI Ultra".into(),
        model_display: "Gemini 4 Neon (XHigh)".into(),
        agent_state: "working".into(),
        context_used_pct: Some(12.0),
        context_window_size: Some(1_048_576),
        official_cost_usd: None,
        buckets: vec![
            make_b("gemini-weekly", 0.8334, reset_wk),
            make_b("gemini-5h", 0.83, reset_5h_expired),
        ],
    };

    let merged = merge_statusline_quota_with_burn(&dormant_incoming, Some(&existing), None);
    let wk = merged.buckets.iter().find(|b| b.id == "gemini-weekly").unwrap();
    let b5 = merged.buckets.iter().find(|b| b.id == "gemini-5h").unwrap();
    assert!((wk.remaining_fraction.unwrap() - 0.77).abs() < 1e-6);
    assert_eq!(wk.observed_at_utc, Some(t_night));
    assert!((b5.remaining_fraction.unwrap() - 0.91).abs() < 1e-6);
    assert_eq!(b5.reset_time_utc, Some(reset_5h_active));
}

#[test]
fn test_poisoned_weekly_slope_is_unblocked_capped_and_hierarchy_enforced() {
    let (rej_up, s_up) = refine_pct_per_usd(Some(0.05), 10, 0.50, MAX_LONG_WINDOW_PCT_PER_USD);
    assert!((rej_up.unwrap() - 0.05).abs() < 1e-9);
    assert_eq!(s_up, 10);

    let (pulled, s_dn) = refine_pct_per_usd(Some(0.676), 79, 0.05, MAX_LONG_WINDOW_PCT_PER_USD);
    assert!(
        pulled.unwrap() < 0.55,
        "must pull down instead of deadlocking at 0.676"
    );
    assert_eq!(s_dn, 80);

    let now = DateTime::parse_from_rfc3339("2026-12-04T03:03:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let today_start = DateTime::parse_from_rfc3339("2026-12-03T16:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let reset_wk = DateTime::parse_from_rfc3339("2026-12-09T15:47:54Z")
        .unwrap()
        .with_timezone(&Utc);
    let reset_5h = now + Duration::hours(3);

    let raw_poisoned = format!(
        r#"{{"schema_version":1,"captured_at":"{}","payload":{{"plan_tier":"Google AI Ultra","model":{{"display_name":"Gemini 4 Neon (XHigh)"}},"agent_state":"working","quota":{{"gemini-5h":{{"remaining_fraction":0.84,"reset_time":"{}","observed_at":"{}","anchor_day_key":"2026-12-04","anchor_day_units":160.0,"pct_per_usd":0.2159,"calib_samples":51}},"gemini-weekly":{{"remaining_fraction":0.8334,"reset_time":"{}","observed_at":"{}","anchor_day_key":"2026-12-04","anchor_day_units":120.0,"pct_per_usd":0.5434,"calib_samples":80}},"3p-weekly":{{"remaining_fraction":1.0,"reset_time":"1970-01-01T00:00:00+00:00","pct_per_usd":24.9783,"calib_samples":1}}}}}}}}"#,
        now.to_rfc3339(),
        reset_5h.to_rfc3339(),
        now.to_rfc3339(),
        reset_wk.to_rfc3339(),
        now.to_rfc3339(),
    );
    let mut parsed = parse_statusline_payload(&raw_poisoned, now).unwrap();
    let p3 = parsed.buckets.iter().find(|b| b.id == "3p-weekly").unwrap();
    assert!(p3.pct_per_usd.is_none());

    parsed.apply_local_projection(|_, _| Some(168.0), now);
    let wk_proj = parsed.buckets.iter().find(|b| b.id == "gemini-weekly").unwrap();
    assert!(!wk_proj.is_projected());
    assert!((wk_proj.effective_remaining_pct().unwrap() - 83.34).abs() < 0.05);

    let burn = QuotaBurnContext {
        today_key: "2026-12-04".into(),
        today_start_utc: Some(today_start),
        today_burn: QuotaFamilyBurn {
            gemini: 168.0,
            third_party: 0.0,
            argon: 0.0,
        },
        since_day_burn: Vec::new(),
        window_burn_by_bucket: Vec::new(),
    };
    let merged = merge_statusline_quota_with_burn(&parsed, Some(&parsed), Some(&burn));
    let wk_m = merged.buckets.iter().find(|b| b.id == "gemini-weekly").unwrap();
    assert!(wk_m.pct_per_usd.is_none());
    assert_eq!(wk_m.calib_samples, 0);

    let mut wk_only = parsed.clone();
    wk_only.buckets.retain(|b| b.id == "gemini-weekly");
    let capped = merge_statusline_quota_with_burn(&wk_only, Some(&wk_only), Some(&burn));
    let wk_c = &capped.buckets[0];
    assert!(wk_c.pct_per_usd.unwrap() < 0.165);
    assert!(wk_c.calib_samples <= 1);
}

#[test]
fn test_primary_bucket_long_window_projection_hysteresis() {
    let now = DateTime::parse_from_rfc3339("2026-12-04T03:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let make_b = |id: &str, off: f64, proj: Option<f64>| QuotaBucket {
        id: id.into(),
        label: friendly_bucket_label(id),
        remaining_fraction: Some(off),
        remaining_amount: None,
        reset_time_utc: Some(now + Duration::hours(if id.contains("5h") { 2 } else { 120 })),
        reset_in_seconds: Some(if id.contains("5h") { 7200 } else { 120 * 3600 }),
        window_seconds: None,
        disabled: false,
        observed_at_utc: Some(now),
        anchor_day_key: Some("2026-12-04".into()),
        anchor_day_units: Some(10.0),
        pct_per_usd: Some(0.05),
        calib_samples: 4,
        calib_ref_fraction: Some(off),
        calib_ref_day_key: Some("2026-12-04".into()),
        calib_ref_day_units: Some(10.0),
        projected_remaining_fraction: proj,
        delta_units_since_anchor: 20.0,
        rebound_since_utc: None,
        rebound_count: 0,
    };

    let snap_marginal = StatuslineSnapshot {
        captured_at_utc: now,
        plan_tier: "Google AI Ultra".into(),
        model_display: "Gemini 4 Neon".into(),
        agent_state: "working".into(),
        context_used_pct: Some(20.0),
        context_window_size: Some(1_048_576),
        official_cost_usd: None,
        buckets: vec![
            make_b("gemini-5h", 0.832, None),
            make_b("gemini-weekly", 0.834, Some(0.825)),
        ],
    };
    assert_eq!(snap_marginal.primary_bucket(None).unwrap().id, "gemini-5h");

    let snap_real_tight = StatuslineSnapshot {
        buckets: vec![
            make_b("gemini-5h", 0.86, None),
            make_b("gemini-weekly", 0.82, Some(0.81)),
        ],
        ..snap_marginal.clone()
    };
    assert_eq!(
        snap_real_tight.primary_bucket(None).unwrap().id,
        "gemini-weekly"
    );

    let snap_heavy_drop = StatuslineSnapshot {
        buckets: vec![
            make_b("gemini-5h", 0.832, None),
            make_b("gemini-weekly", 0.834, Some(0.80)),
        ],
        ..snap_marginal
    };
    assert_eq!(
        snap_heavy_drop.primary_bucket(None).unwrap().id,
        "gemini-weekly"
    );
}

#[test]
fn test_codex_quota_provider_windows_expiry_credits_and_alerts() {
    let now = DateTime::parse_from_rfc3339("2026-12-04T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let snap = CodexRateLimitsSnapshot {
        captured_at_utc: now - Duration::minutes(2),
        limit_id: Some("codex".into()),
        limit_name: None,
        plan_type: Some("plus".into()),
        primary: Some(CodexRateLimitWindow {
            used_percent: 88.0,
            window_minutes: Some(300),
            resets_at_utc: Some(now + Duration::hours(2)),
            resets_in_seconds: None,
        }),
        secondary: Some(CodexRateLimitWindow {
            used_percent: 25.0,
            window_minutes: Some(10_080),
            resets_at_utc: Some(now + Duration::days(5)),
            resets_in_seconds: None,
        }),
        credits: Some(CodexCreditsSnapshot {
            has_credits: true,
            unlimited: false,
            balance: Some("14.50".into()),
        }),
    };

    let provider = CodexQuotaProvider::new(Some(snap.clone()));
    assert_eq!(provider.kind(), QuotaProviderKind::Codex);
    assert_eq!(provider.display_name(), "OpenAI Codex CLI");

    let q = provider.snapshot(now).expect("codex provider snapshot");
    assert_eq!(q.provider, QuotaProviderKind::Codex);
    assert_eq!(q.plan_tier, "ChatGPT Plus");
    assert_eq!(q.credits_summary.as_deref(), Some("Credits $14.50"));
    assert_eq!(q.provenance(now), QuotaProvenance::OfficialLive);
    assert_eq!(q.buckets.len(), 2);
    // Tightest active bucket comes first: codex-5h (12% remaining)
    assert_eq!(q.buckets[0].id, "codex-5h");
    assert_eq!(q.buckets[0].label, "Codex 5h");
    assert_eq!(q.buckets[0].compact_tag(), "Cx5h");
    assert_eq!(q.buckets[0].window_seconds, Some(300 * 60));
    assert!((q.buckets[0].remaining_pct().unwrap() - 12.0).abs() < 0.01);
    assert_eq!(q.buckets[1].id, "codex-weekly");
    assert_eq!(q.buckets[1].label, "Codex 7d");
    assert!((q.buckets[1].remaining_pct().unwrap() - 75.0).abs() < 0.01);
    // 3h elapsed out of 5h = 60% time, 88% used -> pace delta +28%
    assert!((q.buckets[0].pace_delta_pct(q.captured_at_utc, now).unwrap() - 28.0).abs() < 0.5);

    // Alerts evaluate Codex buckets cleanly with provider-scoped dedup keys.
    let cfg = BudgetConfig::default(); // warn <= 20%, crit <= 10%
    let alerts = evaluate_alerts_for_providers(
        &cfg,
        "2026-12-04",
        0.0,
        "2026-W49",
        0.0,
        std::slice::from_ref(&q),
        now,
    );
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].severity, AlertSeverity::Warn);
    assert!(alerts[0].dedup_key.starts_with("quota:codex:codex-5h:"));
    assert!(alerts[0].title.contains("Codex 5h"));

    // After primary 5h window expires (3h later), primary is disabled while 7d secondary stays active!
    let later = now + Duration::hours(3);
    let q_later = provider.snapshot(later).expect("later snapshot");
    assert_eq!(q_later.provenance(later), QuotaProvenance::OfficialStale);
    let active_later = q_later.active_buckets(later);
    assert_eq!(active_later.len(), 1);
    assert_eq!(active_later[0].id, "codex-weekly");

    // Overdrawn (>100%) clamps cleanly to 0% remaining without negative values.
    let overdrawn = CodexRateLimitsSnapshot {
        captured_at_utc: now,
        limit_id: Some("codex_spark".into()),
        limit_name: Some("Spark".into()),
        plan_type: Some("pro".into()),
        primary: Some(CodexRateLimitWindow {
            used_percent: 112.5,
            window_minutes: Some(180),
            resets_at_utc: None,
            resets_in_seconds: Some(3600),
        }),
        secondary: None,
        credits: Some(CodexCreditsSnapshot {
            has_credits: false,
            unlimited: true,
            balance: None,
        }),
    };
    let q_od = overdrawn.to_provider_snapshot(now);
    assert_eq!(q_od.plan_tier, "ChatGPT Pro");
    assert_eq!(q_od.credits_summary.as_deref(), Some("Unlimited"));
    assert_eq!(q_od.buckets[0].id, "codex-codex_spark-3h");
    assert_eq!(q_od.buckets[0].label, "Codex Spark 3h");
    assert!((q_od.buckets[0].remaining_pct().unwrap() - 0.0).abs() < 1e-6);
    assert_eq!(q_od.buckets[0].window_seconds, Some(180 * 60));
    assert_eq!(
        q_od.buckets[0].reset_time_utc,
        Some(now + Duration::seconds(3600))
    );
}

#[test]
fn test_multi_provider_polymorphism_and_primary_selection() {
    let now = DateTime::parse_from_rfc3339("2026-12-04T11:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let tmp_sl =
        std::env::temp_dir().join(format!("gauge_provider_poly_{}.json", std::process::id()));
    let agy_json = format!(
        r#"{{"schema_version":1,"captured_at":"{}","payload":{{"plan_tier":"Google AI Pro","model":{{"display_name":"Gemini 4 Neon"}},"quota":{{"gemini-5h":{{"remaining_fraction":0.64,"reset_time":"{}"}}}}}}}}"#,
        (now - Duration::minutes(1)).to_rfc3339(),
        (now + Duration::hours(3)).to_rfc3339(),
    );
    fs::write(&tmp_sl, agy_json).unwrap();

    let agy_provider = AntigravityQuotaProvider::new(Some(tmp_sl.clone()));
    let codex_provider = CodexQuotaProvider::new(Some(CodexRateLimitsSnapshot {
        captured_at_utc: now,
        limit_id: Some("codex".into()),
        limit_name: None,
        plan_type: Some("pro".into()),
        primary: Some(CodexRateLimitWindow {
            used_percent: 42.0,
            window_minutes: Some(300),
            resets_at_utc: Some(now + Duration::hours(4)),
            resets_in_seconds: None,
        }),
        secondary: None,
        credits: None,
    }));

    let providers_dyn: Vec<&dyn QuotaProvider> = vec![&agy_provider, &codex_provider];
    let snapshots: Vec<ProviderQuotaSnapshot> = providers_dyn
        .iter()
        .filter_map(|p| p.snapshot(now))
        .collect();
    let _ = fs::remove_file(&tmp_sl);

    assert_eq!(snapshots.len(), 2);
    // Prefer Antigravity when active agent is Antigravity
    let (p_agy, b_agy) = select_primary_provider_bucket(
        &snapshots,
        Some(QuotaProviderKind::Antigravity),
        Some("gemini-4-neon"),
        now,
    )
    .unwrap();
    assert_eq!(p_agy.provider, QuotaProviderKind::Antigravity);
    assert_eq!(b_agy.id, "gemini-5h");

    // Prefer Codex when active agent is Codex
    let (p_cx, b_cx) =
        select_primary_provider_bucket(&snapshots, Some(QuotaProviderKind::Codex), None, now)
            .unwrap();
    assert_eq!(p_cx.provider, QuotaProviderKind::Codex);
    assert_eq!(b_cx.id, "codex-5h");
    assert!((b_cx.remaining_pct().unwrap() - 58.0).abs() < 0.01);

    // Without preference, pick freshest live provider (Codex captured at `now` > AGY `now - 1m`)
    let (p_auto, _) = select_primary_provider_bucket(&snapshots, None, None, now).unwrap();
    assert_eq!(p_auto.provider, QuotaProviderKind::Codex);
}

#[test]
fn test_codex_huge_corrupted_resets_in_seconds_never_panics() {
    let now = DateTime::parse_from_rfc3339("2026-12-04T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);

    for bad_secs in [i64::MAX, i64::MAX - 1, 9_000_000_000_000_000, -500] {
        let win = CodexRateLimitWindow {
            used_percent: 33.0,
            window_minutes: Some(u64::MAX),
            resets_at_utc: None,
            resets_in_seconds: Some(bad_secs),
        };
        assert_eq!(win.effective_reset_time(now), None);

        let snap = CodexRateLimitsSnapshot {
            captured_at_utc: now,
            limit_id: Some("codex".into()),
            limit_name: None,
            plan_type: Some("plus".into()),
            primary: Some(win),
            secondary: None,
            credits: None,
        };
        let q = snap.to_provider_snapshot(now);
        assert_eq!(q.buckets.len(), 1);
        assert_eq!(q.buckets[0].reset_time_utc, None);
        assert_eq!(q.buckets[0].reset_in_seconds, None);
        assert_eq!(q.buckets[0].window_seconds, None);
        assert!((q.buckets[0].remaining_pct().unwrap() - 67.0).abs() < 0.01);
    }
}

#[test]
fn test_claude_code_quota_provider_expiry_invalid_json_pii_stripping_and_merge() {
    let now = DateTime::parse_from_rfc3339("2026-12-07T08:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let reset_5h = (now + Duration::hours(2)).timestamp();
    let reset_7d = (now + Duration::days(5)).timestamp();

    // 1) Invalid, empty, or unrelated JSON payloads are gracefully rejected without panicking.
    assert!(parse_claude_statusline_payload("", now).is_none());
    assert!(parse_claude_statusline_payload("{broken-json", now).is_none());
    assert!(parse_claude_statusline_payload("[]", now).is_none());
    assert!(parse_claude_statusline_payload(r#"{"foo": 123}"#, now).is_none());

    // 2) Full Claude Code statusLine payload with PII fields -> parsed cleanly, PII stripped on disk.
    let raw = format!(
        r#"{{
            "session_id": "sess-secret-999",
            "transcript_path": "C:\\Users\\alice\\secret-repo\\transcript.jsonl",
            "cwd": "C:\\Users\\alice\\secret-repo",
            "workspace": {{"current_dir": "C:\\Users\\alice\\secret-repo"}},
            "email": "alice@example.com",
            "model": {{"id": "claude-opus-4-6", "display_name": "Opus 4.6"}},
            "context_window": {{"used_percentage": 38.5, "context_window_size": 200000}},
            "cost": {{"total_cost_usd": 2.45, "total_api_duration_ms": 18500, "total_duration_ms": 95000}},
            "rate_limits": {{
                "five_hour": {{"used_percentage": 84.0, "resets_at": {reset_5h}}},
                "seven_day": {{"used_percentage": 20.0, "resets_at": {reset_7d}}},
                "seven_day_sonnet": {{"used_percentage": 12.0, "resets_at": {reset_7d}}}
            }}
        }}"#
    );
    let parsed = parse_claude_statusline_payload(&raw, now).expect("valid claude payload");
    assert_eq!(parsed.model_id, "claude-opus-4-6");
    assert_eq!(parsed.model_display, "Opus 4.6");
    assert!((parsed.session_cost_usd.unwrap() - 2.45).abs() < 1e-6);
    assert_eq!(parsed.total_api_duration_ms, Some(18_500));
    assert_eq!(parsed.extra_windows.len(), 1);

    let tmp_state = std::env::temp_dir().join(format!(
        "gauge_claude_quota_test_{}.json",
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp_state);
    save_claude_statusline_state(&tmp_state, &parsed).unwrap();
    let disk_text = fs::read_to_string(&tmp_state).unwrap();
    assert!(!disk_text.contains("sess-secret-999"), "PII leaked: {disk_text}");
    assert!(!disk_text.contains("alice"), "PII leaked: {disk_text}");
    assert!(!disk_text.contains("secret-repo"), "PII leaked: {disk_text}");
    assert!(!disk_text.contains("transcript_path"), "PII leaked: {disk_text}");

    // 3) Hot-reloading ClaudeCodeQuotaProvider + active/expired/stale transitions + alerts.
    let provider = ClaudeCodeQuotaProvider::new(Some(tmp_state.clone()));
    assert_eq!(provider.kind(), QuotaProviderKind::ClaudeCode);
    assert_eq!(provider.display_name(), "Claude Code");

    let q_live = provider.snapshot(now + Duration::minutes(1)).expect("live snapshot");
    assert_eq!(q_live.provider, QuotaProviderKind::ClaudeCode);
    assert_eq!(q_live.provenance(now + Duration::minutes(1)), QuotaProvenance::OfficialLive);
    assert_eq!(q_live.buckets.len(), 3);
    // Tightest bucket first: claude-5h @ 16% remaining
    assert_eq!(q_live.buckets[0].id, "claude-5h");
    assert_eq!(q_live.buckets[0].compact_tag(), "C5h");
    assert!((q_live.buckets[0].remaining_pct().unwrap() - 16.0).abs() < 0.05);
    assert!(q_live.credits_summary.as_deref().unwrap().contains("Session $2.45"));
    assert!(q_live.credits_summary.as_deref().unwrap().contains("API 18.5s"));

    // Alert fires for claude-5h <= 20% warn threshold.
    let alerts = evaluate_alerts_for_providers(
        &BudgetConfig::default(),
        "2026-12-07",
        0.0,
        "2026-W50",
        0.0,
        std::slice::from_ref(&q_live),
        now + Duration::minutes(1),
    );
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].severity, AlertSeverity::Warn);
    assert!(alerts[0].dedup_key.starts_with("quota:claude_code:claude-5h:"));

    // After 15 minutes (>10m staleness) while windows are still active -> OfficialStale.
    let t_stale = now + Duration::minutes(15);
    let q_stale = provider.snapshot(t_stale).expect("stale snapshot");
    assert_eq!(q_stale.provenance(t_stale), QuotaProvenance::OfficialStale);

    // After 3 hours, 5h window has expired (disabled = true) while 7d remains active!
    let t_after_5h = now + Duration::hours(3);
    let q_after_5h = provider.snapshot(t_after_5h).expect("after 5h");
    let active_after_5h = q_after_5h.active_buckets(t_after_5h);
    assert_eq!(active_after_5h.len(), 2);
    assert!(active_after_5h.iter().all(|b| b.id != "claude-5h"));

    // After 6 days, ALL windows expired -> provenance drops cleanly to LocalEstimate.
    let t_all_expired = now + Duration::days(6);
    let q_expired = provider.snapshot(t_all_expired).expect("all expired");
    assert_eq!(q_expired.provenance(t_all_expired), QuotaProvenance::LocalEstimate);
    assert!(q_expired.active_buckets(t_all_expired).is_empty());

    // 4) Anti-rollback merge within the same window + rollover to a newer window.
    let mut lower_inc = parsed.clone();
    lower_inc.captured_at_utc = now + Duration::seconds(30);
    lower_inc.five_hour.as_mut().unwrap().used_percentage = 65.0; // stale concurrent terminal
    let merged_same = merge_claude_statusline_state(&lower_inc, Some(&parsed), now + Duration::seconds(30));
    assert!((merged_same.five_hour.as_ref().unwrap().used_percentage - 84.0).abs() < 1e-6);

    let mut rollover_inc = parsed.clone();
    rollover_inc.captured_at_utc = now + Duration::hours(3);
    rollover_inc.five_hour = Some(ClaudeRateLimitWindow {
        used_percentage: 5.0,
        resets_at_utc: Some(now + Duration::hours(7)),
    });
    let merged_roll = merge_claude_statusline_state(&rollover_inc, Some(&parsed), now + Duration::hours(3));
    assert!((merged_roll.five_hour.as_ref().unwrap().used_percentage - 5.0).abs() < 1e-6);

    let _ = fs::remove_file(&tmp_state);
}

#[test]
fn test_claude_statusline_safe_settings_install_uninstall_in_temp_dir() {
    let base = std::env::temp_dir().join(format!(
        "gauge_claude_sl_installer_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    let claude_dir = base.join(".claude");
    fs::create_dir_all(&claude_dir).unwrap();
    let settings = claude_dir.join("settings.json");
    let exe = base.join("agy-statusline.exe");

    fs::write(&settings, "{\n  \"permissions\": {\"defaultMode\": \"default\"}\n}\n").unwrap();
    assert_eq!(
        inspect_claude_statusline_at(&settings, &exe),
        CliStatuslineStatus::NotConfigured
    );

    let out1 = install_claude_statusline_at(&settings, &exe, false).unwrap();
    assert!(!out1.already_current);
    assert!(out1.backup_path.as_deref().is_some_and(Path::exists));
    assert!(matches!(
        inspect_claude_statusline_at(&settings, &exe),
        CliStatuslineStatus::ManagedCurrent { .. }
    ));

    let body: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(body["permissions"]["defaultMode"], "default");
    assert_eq!(body["statusLine"]["type"], "command");
    assert!(body["statusLine"]["command"]
        .as_str()
        .unwrap()
        .contains("--provider claude"));

    // Idempotent second install
    let out2 = install_claude_statusline_at(&settings, &exe, false).unwrap();
    assert!(out2.already_current);

    // Safe uninstall removes only Gauge statusLine
    assert!(uninstall_claude_statusline_at(&settings).unwrap());
    assert_eq!(
        inspect_claude_statusline_at(&settings, &exe),
        CliStatuslineStatus::NotConfigured
    );

    // Third-party statusLine is protected unless forced
    fs::write(
        &settings,
        r#"{"statusLine":{"type":"command","command":"node my-custom-claude-bar.js"}}"#,
    )
    .unwrap();
    assert!(matches!(
        inspect_claude_statusline_at(&settings, &exe),
        CliStatuslineStatus::ThirdParty { .. }
    ));
    assert!(install_claude_statusline_at(&settings, &exe, false).is_err());
    assert!(uninstall_claude_statusline_at(&settings).is_err());

    // G-06: force-install over third-party followed by uninstall must preserve original pre-install backup.
    let orig_claude_bytes = fs::read(&settings).unwrap();
    let forced = install_claude_statusline_at(&settings, &exe, true).unwrap();
    assert!(forced.replaced_third_party);
    let pre_install_bak = claude_dir.join("settings.json.gauge.bak");
    assert_eq!(fs::read(&pre_install_bak).unwrap(), orig_claude_bytes);
    assert!(uninstall_claude_statusline_at(&settings).unwrap());
    assert_eq!(
        fs::read(&pre_install_bak).unwrap(),
        orig_claude_bytes,
        "Claude uninstall must not clobber original third-party settings.json.gauge.bak"
    );
    assert!(claude_dir.join("settings.json.gauge.uninstall.bak").is_file());

    // Same G-06 check for Antigravity CLI settings.json.
    let agy_dir = base.join("antigravity-cli");
    fs::create_dir_all(&agy_dir).unwrap();
    let agy_settings = agy_dir.join("settings.json");
    let orig_agy = br#"{"statusLine":{"type":"command","command":"node third-party-agy.mjs"}}"#;
    fs::write(&agy_settings, orig_agy).unwrap();
    let forced_agy = install_cli_statusline_at(&agy_settings, &exe, true).unwrap();
    assert!(forced_agy.replaced_third_party);
    assert!(uninstall_cli_statusline_at(&agy_settings).unwrap());
    assert_eq!(
        fs::read(agy_dir.join("settings.json.gauge.bak")).unwrap(),
        orig_agy,
        "Antigravity uninstall must preserve original third-party settings.json.gauge.bak"
    );
    assert!(agy_dir.join("settings.json.gauge.uninstall.bak").is_file());

    // E-03: Claude session_summary rounds 119_600 ms cleanly to 2m00s (never 1m60s).
    let snap_round = ClaudeStatuslineSnapshot {
        captured_at_utc: Utc::now(),
        model_id: "claude-opus-4-6".into(),
        model_display: "Opus 4.6".into(),
        plan_tier: String::new(),
        context_used_pct: None,
        context_window_size: None,
        session_cost_usd: None,
        total_api_duration_ms: Some(119_600),
        total_duration_ms: None,
        five_hour: None,
        seven_day: None,
        extra_windows: Vec::new(),
    };
    assert_eq!(snap_round.session_summary().as_deref(), Some("API 2m00s"));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn test_same_window_server_quota_rebound_unblocks_via_sibling_or_sustained_readings() {
    let t_old = DateTime::parse_from_rfc3339("2026-12-22T02:20:50Z")
        .unwrap()
        .with_timezone(&Utc);
    let t0 = DateTime::parse_from_rfc3339("2026-12-25T03:42:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let reset_wk = DateTime::parse_from_rfc3339("2026-12-27T04:36:37Z")
        .unwrap()
        .with_timezone(&Utc);
    let reset_5h = DateTime::parse_from_rfc3339("2026-12-25T07:35:42Z")
        .unwrap()
        .with_timezone(&Utc);
    let reset_5h_expired = t_old + Duration::hours(3);

    let make_b = |id: &str, rem: f64, reset: DateTime<Utc>, obs: Option<DateTime<Utc>>| QuotaBucket {
        id: id.into(),
        label: friendly_bucket_label(id),
        remaining_fraction: Some(rem),
        remaining_amount: None,
        reset_time_utc: Some(reset),
        reset_in_seconds: Some((reset - t0).num_seconds().max(0)),
        window_seconds: None,
        disabled: false,
        observed_at_utc: obs,
        anchor_day_key: obs.map(|_| "2026-12-22".into()),
        anchor_day_units: obs.map(|_| 54.22),
        pct_per_usd: obs.map(|_| 0.10),
        calib_samples: if obs.is_some() { 191 } else { 0 },
        calib_ref_fraction: obs.map(|_| rem),
        calib_ref_day_key: obs.map(|_| "2026-12-22".into()),
        calib_ref_day_units: obs.map(|_| 54.22),
        projected_remaining_fraction: None,
        delta_units_since_anchor: 0.0,
        rebound_since_utc: None,
        rebound_count: 0,
    };

    let make_snap = |ts: DateTime<Utc>, buckets: Vec<QuotaBucket>| StatuslineSnapshot {
        captured_at_utc: ts,
        plan_tier: "Google AI Ultra".into(),
        model_display: "Gemini Neon (XHigh)".into(),
        agent_state: "working".into(),
        context_used_pct: Some(20.0),
        context_window_size: Some(1_048_576),
        official_cost_usd: None,
        buckets,
    };

    let burn_today = QuotaBurnContext {
        today_key: "2026-12-25".into(),
        today_start_utc: None,
        today_burn: QuotaFamilyBurn {
            gemini: 18.5,
            third_party: 0.0,
            argon: 0.0,
        },
        since_day_burn: Vec::new(),
        window_burn_by_bucket: Vec::new(),
    };

    let existing = make_snap(
        t0,
        vec![
            make_b("gemini-weekly", 0.1739, reset_wk, Some(t_old)),
            make_b("gemini-5h", 0.9769, reset_5h, Some(t0)),
        ],
    );

    // 1) Sibling bucket strictly drops in the same RPC -> immediate rebound acceptance on >= +1% jump.
    let t1 = t0 + Duration::seconds(20);
    let inc_fresher = make_snap(
        t1,
        vec![
            make_b("gemini-weekly", 0.99, reset_wk, None),
            make_b("gemini-5h", 0.9657, reset_5h, None),
        ],
    );
    let m1 = merge_statusline_quota_with_burn(&inc_fresher, Some(&existing), Some(&burn_today));
    let wk1 = m1.buckets.iter().find(|b| b.id == "gemini-weekly").unwrap();
    assert!((wk1.remaining_fraction.unwrap() - 0.99).abs() < 1e-6);
    assert_eq!(wk1.observed_at_utc, Some(t1));
    assert_eq!(wk1.anchor_day_key.as_deref(), Some("2026-12-25"));
    assert!(wk1.pct_per_usd.is_none(), "stale pre-bump weekly slope must reset");
    assert_eq!(wk1.calib_samples, 0);
    assert!(wk1.rebound_since_utc.is_none());
    assert_eq!(wk1.rebound_count, 0);

    // 2) Sub-1% upward jitter stays suppressed even when sibling bucket drops.
    let inc_jitter = make_snap(
        t1,
        vec![
            make_b("gemini-weekly", 0.1790, reset_wk, None),
            make_b("gemini-5h", 0.9657, reset_5h, None),
        ],
    );
    let m_jitter = merge_statusline_quota_with_burn(&inc_jitter, Some(&existing), Some(&burn_today));
    let wk_j = m_jitter.buckets.iter().find(|b| b.id == "gemini-weekly").unwrap();
    assert!((wk_j.remaining_fraction.unwrap() - 0.1739).abs() < 1e-6);
    assert_eq!(wk_j.observed_at_utc, Some(t_old));

    // 3) Dormant snapshot with lagging expired 5h window can NEVER trigger or confirm rebound, even after > 90s.
    let dormant_1 = make_snap(
        t0 + Duration::seconds(10),
        vec![
            make_b("gemini-weekly", 0.99, reset_wk, None),
            make_b("gemini-5h", 0.80, reset_5h_expired, None),
        ],
    );
    let dm1 = merge_statusline_quota_with_burn(&dormant_1, Some(&existing), None);
    let dormant_2 = make_snap(
        t0 + Duration::seconds(120),
        vec![
            make_b("gemini-weekly", 0.99, reset_wk, None),
            make_b("gemini-5h", 0.80, reset_5h_expired, None),
        ],
    );
    let dm2 = merge_statusline_quota_with_burn(&dormant_2, Some(&dm1), None);
    let wk_dm = dm2.buckets.iter().find(|b| b.id == "gemini-weekly").unwrap();
    assert!((wk_dm.remaining_fraction.unwrap() - 0.1739).abs() < 1e-6);
    assert!(wk_dm.rebound_since_utc.is_none());

    // 4) Idle session (sibling bucket unchanged): confirms after >= 90s across >= 2 readings & persists round-trip.
    let idle_1 = make_snap(
        t0 + Duration::seconds(5),
        vec![
            make_b("gemini-weekly", 0.99, reset_wk, None),
            make_b("gemini-5h", 0.9769, reset_5h, None),
        ],
    );
    let s1 = merge_statusline_quota_with_burn(&idle_1, Some(&existing), Some(&burn_today));
    let wk_s1 = s1.buckets.iter().find(|b| b.id == "gemini-weekly").unwrap();
    assert!((wk_s1.remaining_fraction.unwrap() - 0.1739).abs() < 1e-6);
    assert_eq!(wk_s1.rebound_since_utc, Some(t0 + Duration::seconds(5)));
    assert_eq!(wk_s1.rebound_count, 1);

    let tmp = std::env::temp_dir().join(format!("gauge_rebound_rt_{}.json", std::process::id()));
    save_statusline_state(&tmp, &s1).unwrap();
    let s1_reloaded = load_statusline_state(&tmp).expect("reload rebound streak");
    let _ = fs::remove_file(&tmp);
    let wk_rel = s1_reloaded
        .buckets
        .iter()
        .find(|b| b.id == "gemini-weekly")
        .unwrap();
    assert_eq!(wk_rel.rebound_since_utc, Some(t0 + Duration::seconds(5)));
    assert_eq!(wk_rel.rebound_count, 1);

    // Still under 90s -> does not flip early.
    let idle_early = make_snap(
        t0 + Duration::seconds(40),
        vec![
            make_b("gemini-weekly", 0.99, reset_wk, None),
            make_b("gemini-5h", 0.9769, reset_5h, None),
        ],
    );
    let s2 = merge_statusline_quota_with_burn(&idle_early, Some(&s1_reloaded), Some(&burn_today));
    let wk_s2 = s2.buckets.iter().find(|b| b.id == "gemini-weekly").unwrap();
    assert!((wk_s2.remaining_fraction.unwrap() - 0.1739).abs() < 1e-6);
    assert_eq!(wk_s2.rebound_count, 2);

    // An active terminal confirming 0.1739 cancels the streak cleanly.
    let confirm_low = make_snap(
        t0 + Duration::seconds(60),
        vec![
            make_b("gemini-weekly", 0.1739, reset_wk, None),
            make_b("gemini-5h", 0.9769, reset_5h, None),
        ],
    );
    let s_cancel = merge_statusline_quota_with_burn(&confirm_low, Some(&s2), Some(&burn_today));
    let wk_c = s_cancel
        .buckets
        .iter()
        .find(|b| b.id == "gemini-weekly")
        .unwrap();
    assert!(wk_c.rebound_since_utc.is_none());
    assert_eq!(wk_c.rebound_count, 0);

    // Uninterrupted >= 90s (and <= 600s) confirms and unlocks.
    let idle_confirm = make_snap(
        t0 + Duration::seconds(100),
        vec![
            make_b("gemini-weekly", 0.99, reset_wk, None),
            make_b("gemini-5h", 0.9769, reset_5h, None),
        ],
    );
    let s3 = merge_statusline_quota_with_burn(&idle_confirm, Some(&s2), Some(&burn_today));
    let wk_s3 = s3.buckets.iter().find(|b| b.id == "gemini-weekly").unwrap();
    assert!((wk_s3.remaining_fraction.unwrap() - 0.99).abs() < 1e-6);
    assert_eq!(wk_s3.observed_at_utc, Some(t0 + Duration::seconds(100)));
    assert!(wk_s3.rebound_since_utc.is_none());
    assert_eq!(wk_s3.rebound_count, 0);

    // 5) Stale rebound streak (> 10m gap between two isolated samples) restarts at count=1 instead of flipping.
    let idle_stale_gap = make_snap(
        t0 + Duration::seconds(700),
        vec![
            make_b("gemini-weekly", 0.99, reset_wk, None),
            make_b("gemini-5h", 0.9769, reset_5h, None),
        ],
    );
    let s_expired =
        merge_statusline_quota_with_burn(&idle_stale_gap, Some(&s1_reloaded), Some(&burn_today));
    let wk_exp = s_expired
        .buckets
        .iter()
        .find(|b| b.id == "gemini-weekly")
        .unwrap();
    assert!((wk_exp.remaining_fraction.unwrap() - 0.1739).abs() < 1e-6);
    assert_eq!(wk_exp.rebound_since_utc, Some(t0 + Duration::seconds(700)));
    assert_eq!(wk_exp.rebound_count, 1);
}
