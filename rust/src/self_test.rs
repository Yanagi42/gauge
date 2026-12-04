//! Headless `--self-test` / `--self-test-dash` benchmark & view-exerciser harness.

use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::Instant;

use crate::app::{with_app, CREATE_NO_WINDOW};
use crate::dashboard::{
    BreakdownMode, DailyViewMode, ModelViewMode, OverviewTopMode, Tab, WeeklyMode,
};
use crate::stats::DateScope;
use crate::telemetry::window_dpi_scale;

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(crate) struct DashChildReport {
    pub(crate) ready_ms: f64,
    pub(crate) dash_open_mb: f64,
    pub(crate) sessions: usize,
    pub(crate) total_tokens: u64,
}

pub(crate) fn parse_dash_child_ok_line(line: &str) -> Option<(usize, u64, f64)> {
    if !line.starts_with("SELF_TEST_DASH_OK ") {
        return None;
    }
    let mut sessions = None;
    let mut total_tokens = None;
    let mut dash_open_mb = None;
    for tok in line.split_whitespace().skip(1) {
        if let Some(v) = tok.strip_prefix("sessions=") {
            sessions = v.parse().ok();
        } else if let Some(v) = tok.strip_prefix("total_tokens=") {
            total_tokens = v.parse().ok();
        } else if let Some(v) = tok.strip_prefix("dash_open_mb=") {
            dash_open_mb = v.parse().ok();
        }
    }
    Some((sessions?, total_tokens?, dash_open_mb?))
}

pub(crate) fn run_self_test_dash_child(
    quick: bool,
    light_theme: bool,
    forward_args: &[String],
) -> Option<DashChildReport> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = Command::new(exe);
    cmd.arg("--dashboard-only")
        .arg("--self-test-dash")
        .arg("--allow-multiple")
        .arg(if light_theme { "--light" } else { "--dark" })
        .args(forward_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    if quick {
        cmd.arg("--self-test-quick");
    }
    let t0 = Instant::now();
    let mut guard = ChildGuard(Some(cmd.spawn().ok()?));
    let stdout = guard.0.as_mut()?.stdout.take()?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut ready_ms = None;
    let mut parsed_ok = None;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed == "SELF_TEST_DASH_READY" && ready_ms.is_none() {
                    ready_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                } else if let Some(ok) = parse_dash_child_ok_line(trimmed) {
                    parsed_ok = Some(ok);
                }
            }
            Err(_) => break,
        }
    }
    if let Some(mut child) = guard.0.take() {
        let _ = child.wait();
    }
    let (sessions, total_tokens, dash_open_mb) = parsed_ok?;
    Some(DashChildReport {
        ready_ms: ready_ms.unwrap_or_else(|| t0.elapsed().as_secs_f64() * 1000.0),
        dash_open_mb,
        sessions,
        total_tokens,
    })
}

pub(crate) fn exercise_all_dashboard_views() {
    for (cost_m, priv_m) in [(false, false), (true, false), (false, true)] {
        for tab in [
            Tab::Overview,
            Tab::Daily,
            Tab::Weekly,
            Tab::Models,
            Tab::Sessions,
            Tab::Calls,
            Tab::System,
        ] {
            with_app(|app| {
                if tab == Tab::System {
                    app.telemetry.refresh_self_private_mb();
                }
                let alert_lvl = app.alert_level_u8();
                if let (Some(factories), Some(fonts), Some(hwnd), Some(view)) =
                    (&app.factories, &app.fonts, app.dash_hwnd, &mut app.dash_view)
                {
                    view.cost_mode = cost_m;
                    view.privacy_mode = priv_m;
                    view.active_tab = tab;
                    let dpi = window_dpi_scale(hwnd) * 96.0;
                    let _ = view.render_to_hwnd(
                        factories,
                        fonts,
                        hwnd,
                        dpi,
                        &app.snapshot,
                        &app.telemetry,
                        app.human,
                        app.light_theme,
                        alert_lvl,
                    );
                    if tab == Tab::Overview {
                        view.overview_top = OverviewTopMode::WeeklyCompare;
                        view.breakdown_mode = BreakdownMode::Workspace;
                        let _ = view.render_to_hwnd(
                            factories,
                            fonts,
                            hwnd,
                            dpi,
                            &app.snapshot,
                            &app.telemetry,
                            app.human,
                            app.light_theme,
                            alert_lvl,
                        );
                        view.overview_top = OverviewTopMode::QuotaPace;
                        view.breakdown_mode = BreakdownMode::Tools;
                        let _ = view.render_to_hwnd(
                            factories,
                            fonts,
                            hwnd,
                            dpi,
                            &app.snapshot,
                            &app.telemetry,
                            app.human,
                            app.light_theme,
                            alert_lvl,
                        );
                        view.breakdown_mode = BreakdownMode::Source;
                        let _ = view.render_to_hwnd(
                            factories,
                            fonts,
                            hwnd,
                            dpi,
                            &app.snapshot,
                            &app.telemetry,
                            app.human,
                            app.light_theme,
                            alert_lvl,
                        );
                        view.breakdown_mode = BreakdownMode::Model;
                    }
                    if tab == Tab::Daily {
                        view.daily_view = DailyViewMode::Heatmap;
                        let _ = view.render_to_hwnd(
                            factories,
                            fonts,
                            hwnd,
                            dpi,
                            &app.snapshot,
                            &app.telemetry,
                            app.human,
                            app.light_theme,
                            alert_lvl,
                        );
                        view.daily_view = DailyViewMode::Bars;
                    }
                    if tab == Tab::Models {
                        view.model_view = ModelViewMode::Pricing;
                        let _ = view.render_to_hwnd(
                            factories,
                            fonts,
                            hwnd,
                            dpi,
                            &app.snapshot,
                            &app.telemetry,
                            app.human,
                            app.light_theme,
                            alert_lvl,
                        );
                        view.model_view = ModelViewMode::Budget;
                        let _ = view.render_to_hwnd(
                            factories,
                            fonts,
                            hwnd,
                            dpi,
                            &app.snapshot,
                            &app.telemetry,
                            app.human,
                            app.light_theme,
                            alert_lvl,
                        );
                        view.model_view = ModelViewMode::CacheCompare;
                    }
                    if tab == Tab::Weekly {
                        view.weekly_mode = WeeklyMode::Monthly;
                        let _ = view.render_to_hwnd(
                            factories,
                            fonts,
                            hwnd,
                            dpi,
                            &app.snapshot,
                            &app.telemetry,
                            app.human,
                            app.light_theme,
                            alert_lvl,
                        );
                        view.weekly_mode = WeeklyMode::Weekly;
                    }
                    if tab == Tab::Sessions {
                        view.scope = DateScope::Custom;
                        view.mark_data_dirty();
                        let _ = view.render_to_hwnd(
                            factories,
                            fonts,
                            hwnd,
                            dpi,
                            &app.snapshot,
                            &app.telemetry,
                            app.human,
                            app.light_theme,
                            alert_lvl,
                        );
                        view.scope = DateScope::All;
                        view.mark_data_dirty();
                    }
                }
            });
        }
    }
}
