//! Native popup context menus and user-confirmed `/statusline` bridge install/uninstall dialogs.

use chrono::Local;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, FindWindowW, GetCursorPos, IsWindowVisible,
    KillTimer, MessageBoxW, PostQuitMessage, SetForegroundWindow, TrackPopupMenu, IDYES,
    MB_ICONQUESTION, MB_ICONWARNING, MB_YESNO, MF_GRAYED, MF_SEPARATOR, MF_STRING, TPM_LEFTALIGN,
    TPM_RETURNCMD, TPM_TOPALIGN,
};

use crate::cli::DashInitialTab;
use crate::commands::{
    ExportCommand, CMD_DOCK_ANCHOR_BASE, CMD_DOCK_ANCHOR_COUNT, CMD_MONITOR_BASE,
    CMD_MONITOR_MAX_COUNT, CMD_OPEN_BUDGET_BRIDGE, CMD_OPEN_CONFIG_DIR, CMD_OPEN_DETAIL,
    CMD_OPEN_SESSIONS_TAB, CMD_PILL_ITEMS_RESET, CMD_PILL_ITEM_BASE, CMD_PILL_ITEM_COUNT,
    CMD_QUICK_RESUME_BASE, CMD_QUICK_RESUME_COUNT, CMD_QUIT, CMD_REDOCK, CMD_REFRESH,
    CMD_SESS_COPY_CMD, CMD_SESS_COPY_DETAIL, CMD_SESS_COPY_ID, CMD_SESS_INSPECT_PARENT,
    CMD_SESS_OPEN_WS, CMD_SESS_RESUME, CMD_SESS_RESUME_PARENT, CMD_SESS_SHOW_CALLS,
    CMD_SESS_SHOW_SUBS, CMD_SESS_TOGGLE_PIN, CMD_TERMINAL_NAMED_PROFILE_BASE,
    CMD_TERMINAL_OPEN_CONFIG, CMD_TERMINAL_PRESET_BASE, CMD_TERMINAL_PRESET_COUNT,
    CMD_TERMINAL_TOGGLE_KEEP_OPEN, CMD_TERMINAL_TOGGLE_NEW_WIN, CMD_TERMINAL_WT_PROFILE_AUTO,
    CMD_TERMINAL_WT_PROFILE_BASE, CMD_TOGGLE_AUTOSTART, CMD_TOGGLE_HIDE_FULLSCREEN,
    CMD_TOGGLE_HUMAN, CMD_TOGGLE_LIGHT, CMD_TOGGLE_NOTIFICATIONS, CMD_TOGGLE_PILL_VISIBLE,
    CMD_TOGGLE_PRIVACY, CMD_TOGGLE_TOPMOST, CMD_TOGGLE_TOP_AUTO_HIDE, CMD_TOGGLE_TRAY_HOVER,
    MAX_TERMINAL_MENU_PROFILES, TIMER_TOP_AUTO_HIDE,
};
use crate::dashboard::{self, ClickAction, DashboardView};
use crate::launcher;
use crate::pill::show_context_menu;
use crate::quota;
use crate::telemetry::{
    apply_win11_frame, copy_text_to_clipboard, get_work_area, is_autostart_enabled,
    is_pill_top_docked, prompt_save_file, set_autostart_enabled, set_coalesced_timer, to_wide_null,
    wide_pcwstr, window_dpi_scale, DockAnchor, PILL_ITEMS_ALL_MASK, PILL_ITEMS_DEFAULT,
};

use super::tray::build_quick_session_menu_items;
use super::window::{
    destroy_dashboard_safe, ensure_pill_topmost_if_needed, hide_dashboard_safe,
    open_dashboard_to_tab_safe, set_pill_topmost_safe, toggle_dashboard_safe,
};
use super::with_app;

pub(crate) fn handle_install_statusline_bridge_safe(hwnd: HWND) {
    if with_app(|app| app.demo_mode).unwrap_or(false) {
        with_app(|app| {
            app.notify_banner("演示模式不修改本机 /statusline 配置", false);
        });
        return;
    }
    let Some(settings_path) = quota::default_agy_cli_settings_path() else {
        with_app(|app| {
            if let Some(view) = &mut app.dash_view {
                view.set_pricing_status("无法定位 ~/.gemini/antigravity-cli/settings.json", true);
                view.set_banner_status("无法定位 Antigravity CLI 配置目录", true);
            }
            app.invalidate_dashboard();
        });
        return;
    };
    let exe_path = quota::resolve_agy_statusline_exe_path();
    let cur_status = quota::inspect_cli_statusline_at(&settings_path, &exe_path);

    let (title, body, icon_flag, force_replace) = match &cur_status {
        quota::CliStatuslineStatus::CliDirMissing => {
            with_app(|app| {
                if let Some(view) = &mut app.dash_view {
                    view.refresh_statusline_bridge_state();
                    view.set_pricing_status("未检测到 ~/.gemini/antigravity-cli 目录，请先运行一次 agy CLI", true);
                    view.set_banner_status("未检测到 Antigravity CLI 配置目录", true);
                }
                app.invalidate_dashboard();
            });
            return;
        }
        quota::CliStatuslineStatus::ParseError(err) => {
            with_app(|app| {
                if let Some(view) = &mut app.dash_view {
                    view.refresh_statusline_bridge_state();
                    view.set_pricing_status(format!("settings.json 解析失败，已中止：{err}"), true);
                    view.set_banner_status("settings.json 格式异常，为安全已中止写入", true);
                }
                app.invalidate_dashboard();
            });
            return;
        }
        quota::CliStatuslineStatus::ThirdParty { command } => (
            "检测到已有其他 /statusline 配置",
            format!(
                "当前 settings.json 已配置其他 statusLine 命令：\n{command}\n\n\
                 Gauge 默认不覆盖第三方状态栏。若继续替换，写入前会先自动备份原文件为 settings.json.gauge.bak。\n\n\
                 确认替换为 Gauge ({}) 吗？",
                exe_path.display()
            ),
            MB_ICONWARNING,
            true,
        ),
        quota::CliStatuslineStatus::ManagedOtherPath { command } => (
            "更新 Antigravity CLI /statusline 配置",
            format!(
                "检测到 settings.json 中的 agy-statusline 路径或格式需要更新：\n{command}\n\n\
                 将更新为当前无引号兼容格式：\n{}\n\n\
                 写入前自动备份原文件为 settings.json.gauge.bak，保留其他全部设置。确认更新吗？",
                quota::format_statusline_command_value(&exe_path)
            ),
            MB_ICONQUESTION,
            false,
        ),
        _ => (
            "一键接入 Antigravity CLI /statusline",
            format!(
                "将在 {} 中写入 statusLine 项，指向本机：\n{}\n\n\
                 • 写入前自动备份原文件为 settings.json.gauge.bak\n\
                 • 完整保留其他所有字段，绝不触碰账号凭证或数据库\n\
                 • 之后在面板切换底栏风格不再修改该文件\n\n\
                 确认一键接入吗？",
                settings_path.display(),
                exe_path.display()
            ),
            MB_ICONQUESTION,
            false,
        ),
    };

    let title_w = to_wide_null(title);
    let body_w = to_wide_null(&body);
    let confirmed = unsafe {
        MessageBoxW(
            hwnd,
            wide_pcwstr(&body_w),
            wide_pcwstr(&title_w),
            MB_YESNO | icon_flag,
        ) == IDYES
    };
    if !confirmed {
        return;
    }

    let res = quota::install_cli_statusline_at(&settings_path, &exe_path, force_replace);
    with_app(|app| {
        if let Some(view) = &mut app.dash_view {
            view.refresh_statusline_bridge_state();
            match res {
                Ok(out) if out.already_current => {
                    view.set_pricing_status("当前已接入本机 agy-statusline.exe，无需重复写入", false);
                    view.set_banner_status("当前已接入 Gauge /statusline", false);
                }
                Ok(out) => {
                    let msg = if out.backup_path.is_some() {
                        "已接入 /statusline（原文件已备份为 settings.json.gauge.bak），在 agy 对话刷新后即同步配额"
                    } else {
                        "已接入 /statusline，在 agy CLI 对话刷新后自动同步官方配额"
                    };
                    view.set_pricing_status(msg, false);
                    view.set_banner_status(msg, false);
                }
                Err(err) => {
                    view.set_pricing_status(format!("接入失败：{err}"), true);
                    view.set_banner_status(format!("接入失败：{err}"), true);
                }
            }
        }
        app.invalidate_dashboard();
    });
}

pub(crate) fn handle_uninstall_statusline_bridge_safe(hwnd: HWND) {
    if with_app(|app| app.demo_mode).unwrap_or(false) {
        with_app(|app| {
            app.notify_banner("演示模式不修改本机 /statusline 配置", false);
        });
        return;
    }
    let Some(settings_path) = quota::default_agy_cli_settings_path() else {
        return;
    };
    let title_w = to_wide_null("取消 Gauge /statusline 接入");
    let body = format!(
        "将从 {} 中移除 Gauge 接入的 statusLine 项（先备份为 settings.json.gauge.uninstall.bak），其他配置保持不变。\n\n确认取消接入吗？",
        settings_path.display()
    );
    let body_w = to_wide_null(&body);
    let confirmed = unsafe {
        MessageBoxW(
            hwnd,
            wide_pcwstr(&body_w),
            wide_pcwstr(&title_w),
            MB_YESNO | MB_ICONQUESTION,
        ) == IDYES
    };
    if !confirmed {
        return;
    }
    let res = quota::uninstall_cli_statusline_at(&settings_path);
    with_app(|app| {
        if let Some(view) = &mut app.dash_view {
            view.refresh_statusline_bridge_state();
            match res {
                Ok(true) => {
                    let msg = "已取消 Gauge /statusline 接入（卸载前配置已备份为 settings.json.gauge.uninstall.bak）";
                    view.set_pricing_status(msg, false);
                    view.set_banner_status(msg, false);
                }
                Ok(false) => {
                    view.set_pricing_status("未发现 Gauge /statusline 配置", false);
                }
                Err(err) => {
                    view.set_pricing_status(format!("取消接入失败：{err}"), true);
                    view.set_banner_status(format!("取消接入失败：{err}"), true);
                }
            }
        }
        app.invalidate_dashboard();
    });
}

pub(crate) fn show_export_menu_safe(hwnd: HWND) {
    let pt = with_app(|app| {
        if let Some(r) = app.dash_view.as_ref().and_then(|v| v.export_btn_rect) {
            let scale = window_dpi_scale(hwnd);
            let mut p = POINT {
                x: (r.left * scale).round() as i32,
                y: ((r.bottom + 4.0) * scale).round() as i32,
            };
            unsafe {
                let _ = ClientToScreen(hwnd, &mut p);
            }
            return p;
        }
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        p
    })
    .unwrap_or_default();

    let chosen = unsafe {
        let Ok(hmenu) = CreatePopupMenu() else {
            return;
        };
        let add_item = |id: u32, label: &str| {
            let w = to_wide_null(label);
            let _ = AppendMenuW(hmenu, MF_STRING, id as usize, wide_pcwstr(&w));
        };
        add_item(ExportCommand::SnapshotJson.to_cmd_id(), "导出当前统计快照 (JSON)...");
        add_item(ExportCommand::SessionsCsv.to_cmd_id(), "导出当前会话列表 (CSV)...");
        add_item(ExportCommand::CallsCsv.to_cmd_id(), "导出当前调用记录 (CSV)...");
        add_item(ExportCommand::DailyCsv.to_cmd_id(), "导出每日汇总表 (CSV)...");
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        add_item(ExportCommand::CopyStatuslineCommand.to_cmd_id(), "复制 /statusline 快捷指令");
        add_item(ExportCommand::CopyStatuslineConfig.to_cmd_id(), "复制 /statusline 配置片段 (JSON)");

        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            hmenu,
            TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        )
        .0 as u32;
        let _ = DestroyMenu(hmenu);
        if cmd == 0 { None } else { Some(cmd) }
    };

    let Some(export_cmd) = chosen.and_then(ExportCommand::from_cmd_id) else {
        return;
    };

    match export_cmd {
        ExportCommand::CopyStatuslineCommand => {
            let tui_cmd = DashboardView::format_statusline_tui_command();
            if copy_text_to_clipboard(hwnd, &tui_cmd) {
                with_app(|app| {
                    if let Some(view) = &mut app.dash_view {
                        view.set_banner_status(
                            "已复制 /statusline 快捷指令（在 agy 终端内直接粘贴回车即可接入）",
                            false,
                        );
                    }
                    app.invalidate_dashboard();
                });
            }
            return;
        }
        ExportCommand::CopyStatuslineConfig => {
            let snippet = DashboardView::format_statusline_config_snippet();
            if copy_text_to_clipboard(hwnd, &snippet) {
                with_app(|app| {
                    if let Some(view) = &mut app.dash_view {
                        view.set_banner_status(
                            "已复制 /statusline 配置 JSON（粘入 ~/.gemini/antigravity-cli/settings.json）",
                            false,
                        );
                    }
                    app.invalidate_dashboard();
                });
            }
            return;
        }
        ExportCommand::SnapshotJson
        | ExportCommand::SessionsCsv
        | ExportCommand::DailyCsv
        | ExportCommand::CallsCsv => {}
    }

    let today_str = Local::now().date_naive().format("%Y%m%d").to_string();
    let Some(spec) = export_cmd.save_file_spec(&today_str) else {
        return;
    };

    let Some(path) = prompt_save_file(
        hwnd,
        &spec.default_name,
        spec.filter_label,
        spec.filter_pattern,
        spec.ext,
    ) else {
        return;
    };

    let content = with_app(|app| {
        let view = app.dash_view.as_ref()?;
        match export_cmd {
            ExportCommand::SnapshotJson => Some(view.export_snapshot_json(&app.snapshot)),
            ExportCommand::SessionsCsv => Some(view.export_sessions_csv(Some(&app.snapshot))),
            ExportCommand::DailyCsv => Some(view.export_daily_csv(&app.snapshot)),
            ExportCommand::CallsCsv => Some(view.export_calls_csv(Some(&app.snapshot))),
            ExportCommand::CopyStatuslineConfig | ExportCommand::CopyStatuslineCommand => None,
        }
    })
    .flatten();

    let Some(body) = content else {
        return;
    };

    let write_res = std::fs::write(&path, body.as_bytes());
    with_app(|app| {
        if let Some(view) = &mut app.dash_view {
            match write_res {
                Ok(()) => {
                    let fname = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("导出文件");
                    let priv_note = if view.privacy_mode { "（已脱敏）" } else { "" };
                    view.set_banner_status(format!("已导出至 {fname}{priv_note}"), false);
                }
                Err(e) => {
                    view.set_banner_status(format!("导出失败：{e}"), true);
                }
            }
        }
        app.invalidate_dashboard();
    });
}

pub(crate) fn show_session_context_menu_safe(hwnd: HWND, cid: String, anchor: Option<POINT>) {
    let info = with_app(|app| {
        let s = app.lookup_session(&cid)?;
        let cap = launcher::classify_resume_capability(&s, &app.snapshot.sessions);
        let has_ws = launcher::normalize_workspace_path_str(&s.workspace).is_some();
        let is_pinned = app
            .snapshot
            .session_meta
            .get(&cid)
            .is_some_and(|m| m.pinned);
        let sub_cnt = app
            .dash_view
            .as_ref()
            .map(|v| v.count_subagents_of(&cid, Some(&app.snapshot)).0)
            .unwrap_or(0);
        let title = s.title.clone();
        let source = s.source;
        let show_multi = app.snapshot.has_non_antigravity();
        let resumable_parent_id = if s.is_subagent {
            launcher::find_resumable_parent(&s, &app.snapshot.sessions)
                .map(|p| p.conversation_id.clone())
        } else {
            None
        };
        let parent_id = resumable_parent_id.clone().or_else(|| match &cap {
            launcher::ResumeCapability::Subagent { parent_id, .. } => parent_id.clone(),
            _ => None,
        });
        Some((
            cap,
            has_ws,
            is_pinned,
            sub_cnt,
            title,
            source,
            show_multi,
            resumable_parent_id,
            parent_id,
        ))
    })
    .flatten();

    let Some((
        cap,
        has_ws,
        is_pinned,
        sub_cnt,
        title,
        source,
        show_multi,
        resumable_parent_id,
        parent_id,
    )) = info
    else {
        return;
    };

    let pt = anchor.unwrap_or_else(|| {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        p
    });

    // Run TrackPopupMenu completely OUTSIDE `with_app` to avoid re-entrant `APP` RefCell panics.
    let chosen = unsafe {
        let Ok(hmenu) = CreatePopupMenu() else {
            return;
        };
        let add_item = |id: u32, label: &str, enabled: bool| {
            let w = to_wide_null(label);
            let flags = MF_STRING | if enabled { Default::default() } else { MF_GRAYED };
            let _ = AppendMenuW(hmenu, flags, id as usize, wide_pcwstr(&w));
        };

        let blocked_msg = cap
            .disabled_reason_cn()
            .or_else(|| cap.blocked_reason().map(launcher::BlockedReason::message_cn))
            .unwrap_or("不支持终端恢复");
        let cli_bin = launcher::cli_binary_name_for_source(source);

        match &cap {
            launcher::ResumeCapability::CliDirect => {
                let lbl = match (show_multi, cli_bin) {
                    (true, Some(bin)) => format!("在终端继续会话 ({bin})\tEnter"),
                    _ => "在终端继续会话\tEnter".to_string(),
                };
                add_item(CMD_SESS_RESUME, &lbl, true);
            }
            launcher::ResumeCapability::Subagent { .. } if resumable_parent_id.is_some() => {
                let lbl = match (show_multi, cli_bin) {
                    (true, Some(bin)) => format!("在终端继续所属父会话 ({bin})"),
                    _ => "在终端继续所属父会话".to_string(),
                };
                add_item(CMD_SESS_RESUME_PARENT, &lbl, true);
                add_item(CMD_SESS_INSPECT_PARENT, "定位所属父会话", true);
            }
            launcher::ResumeCapability::Subagent {
                parent_id: Some(_), ..
            } => {
                add_item(CMD_SESS_INSPECT_PARENT, "定位所属父会话", true);
                add_item(0, blocked_msg, false);
            }
            _ => {
                add_item(0, blocked_msg, false);
            }
        }
        let copy_cmd_lbl = match (show_multi, cli_bin) {
            (true, Some(bin)) if cap.is_direct_resumable() => {
                format!("复制 {bin} 恢复命令\tCtrl+Shift+C")
            }
            _ => "复制恢复命令\tCtrl+Shift+C".to_string(),
        };
        add_item(CMD_SESS_COPY_CMD, &copy_cmd_lbl, cap.is_direct_resumable());
        add_item(CMD_SESS_OPEN_WS, "打开工作区目录\tO", has_ws);
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        add_item(
            CMD_SESS_TOGGLE_PIN,
            if is_pinned { "取消置顶\tS" } else { "置顶会话\tS" },
            true,
        );
        if sub_cnt > 0 {
            add_item(CMD_SESS_SHOW_SUBS, &format!("查看 {} 个子会话", sub_cnt), true);
        }
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
        add_item(CMD_SESS_SHOW_CALLS, "查看调用记录", true);
        add_item(CMD_SESS_COPY_DETAIL, "复制会话明细", true);
        add_item(CMD_SESS_COPY_ID, "复制完整会话 ID", true);

        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            hmenu,
            TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        )
        .0 as u32;
        let _ = DestroyMenu(hmenu);
        if cmd == 0 { None } else { Some(cmd) }
    };

    let Some(cmd) = chosen else {
        return;
    };

    let mut auto_hide = false;
    with_app(|app| match cmd {
        CMD_SESS_RESUME => {
            auto_hide = app.handle_resume_session(hwnd, &cid, true);
        }
        CMD_SESS_RESUME_PARENT => {
            if let Some(pid) = resumable_parent_id.as_deref() {
                auto_hide = app.handle_resume_session(hwnd, pid, true);
            }
        }
        CMD_SESS_INSPECT_PARENT => {
            if let Some(pid) = parent_id {
                if let Some(view) = &mut app.dash_view {
                    let _ = view.apply_action(
                        hwnd,
                        ClickAction::InspectSession(pid),
                        Some(&app.snapshot),
                        &mut app.human,
                        &mut app.light_theme,
                    );
                }
                app.invalidate_dashboard();
            }
        }
        CMD_SESS_COPY_CMD => {
            app.handle_copy_resume_cmd(hwnd, &cid);
        }
        CMD_SESS_OPEN_WS => {
            app.handle_open_workspace(hwnd, &cid);
        }
        CMD_SESS_TOGGLE_PIN => {
            app.handle_toggle_pin(hwnd, &cid);
        }
        CMD_SESS_SHOW_SUBS => {
            if let Some(view) = &mut app.dash_view {
                let _ = view.apply_action(
                    hwnd,
                    ClickAction::FilterSessions(dashboard::SessionFilter::Parent(cid.clone(), title)),
                    Some(&app.snapshot),
                    &mut app.human,
                    &mut app.light_theme,
                );
            }
            app.invalidate_dashboard();
        }
        CMD_SESS_SHOW_CALLS => {
            if let Some(view) = &mut app.dash_view {
                let _ = view.apply_action(
                    hwnd,
                    ClickAction::ShowSessionCalls(cid.clone()),
                    Some(&app.snapshot),
                    &mut app.human,
                    &mut app.light_theme,
                );
            }
            app.invalidate_dashboard();
        }
        CMD_SESS_COPY_DETAIL => {
            if let Some(view) = &mut app.dash_view {
                view.selected_session = Some(cid.clone());
                let _ = view.apply_action(
                    hwnd,
                    ClickAction::CopySessionDetail,
                    Some(&app.snapshot),
                    &mut app.human,
                    &mut app.light_theme,
                );
                view.set_banner_status("已复制会话明细到剪贴板", false);
            }
            app.invalidate_dashboard();
        }
        CMD_SESS_COPY_ID => {
            app.handle_copy_full_session_id(hwnd, &cid);
        }
        _ => {}
    });
    if auto_hide {
        hide_dashboard_safe();
    }
}

pub(crate) fn handle_pill_or_tray_context_menu(hwnd: HWND) {
    let state = with_app(|app| {
        app.pill_menu_open = true;
        let quick_sessions = if app.privacy_mode {
            Vec::new()
        } else {
            build_quick_session_menu_items(&app.snapshot)
        };
        let eff_term = app.effective_terminal_config();
        (
            app.light_theme,
            app.topmost,
            app.human,
            app.privacy_mode,
            app.pill_visible,
            app.tray_hover_mode,
            app.dock_anchor,
            app.custom_pos.is_some(),
            app.top_auto_hide,
            app.notifications_enabled,
            app.hide_on_fullscreen,
            app.monitor_index,
            app.dash_visible,
            app.pill_items,
            quick_sessions,
            eff_term,
        )
    });
    if let Some((
        light,
        topmost,
        human,
        privacy_mode,
        pill_visible,
        tray_hover_mode,
        dock_anchor,
        has_custom_pos,
        top_auto_hide,
        notifications_enabled,
        hide_on_fullscreen,
        mon,
        local_vis,
        items,
        quick_sessions,
        eff_term,
    )) = state
    {
        let autostart = is_autostart_enabled();
        let term_avail = launcher::probe_terminal_availability();
        let wt_profiles = if term_avail.wt {
            launcher::discover_wt_profiles_with_override(eff_term.wt_settings_path.as_deref())
        } else {
            Vec::new()
        };
        let dash_open = local_vis
            || unsafe {
                FindWindowW(w!("GaugeDashboardClass"), None)
                    .map(|h| !h.0.is_null() && IsWindowVisible(h).as_bool())
                    .unwrap_or(false)
            };
        let chosen = show_context_menu(
            hwnd,
            dash_open,
            pill_visible,
            tray_hover_mode,
            dock_anchor,
            has_custom_pos,
            top_auto_hide,
            light,
            topmost,
            human,
            privacy_mode,
            notifications_enabled,
            hide_on_fullscreen,
            autostart,
            mon,
            items,
            &quick_sessions,
            &eff_term,
            &term_avail,
            &wt_profiles,
        );
        with_app(|app| app.pill_menu_open = false);
        let mut handled_topmost = false;
        if let Some(cmd) = chosen {
            match cmd {
                CMD_OPEN_DETAIL => toggle_dashboard_safe(),
                CMD_OPEN_BUDGET_BRIDGE => open_dashboard_to_tab_safe(DashInitialTab::Budget),
                CMD_OPEN_SESSIONS_TAB => open_dashboard_to_tab_safe(DashInitialTab::Sessions),
                c if (CMD_QUICK_RESUME_BASE..CMD_QUICK_RESUME_BASE + CMD_QUICK_RESUME_COUNT)
                    .contains(&c) =>
                {
                    let idx = (c - CMD_QUICK_RESUME_BASE) as usize;
                    if let Some(item) = quick_sessions.get(idx) {
                        with_app(|app| {
                            let _ = app.handle_resume_session(hwnd, &item.conversation_id, false);
                        });
                    }
                }
                c if (CMD_TERMINAL_NAMED_PROFILE_BASE
                    ..CMD_TERMINAL_NAMED_PROFILE_BASE + MAX_TERMINAL_MENU_PROFILES as u32)
                    .contains(&c) =>
                {
                    let idx = (c - CMD_TERMINAL_NAMED_PROFILE_BASE) as usize;
                    if let Some(prof) = eff_term.profiles.get(idx) {
                        if let Some(path) = launcher::default_terminal_config_path() {
                            if let Err(err) =
                                launcher::set_active_profile_in_terminal_json(&path, Some(&prof.name))
                            {
                                with_app(|app| {
                                    if app.notifications_enabled {
                                        if let Some(tray) = &app.tray {
                                            tray.show_balloon("Gauge", &err, false, true);
                                        }
                                    }
                                });
                            }
                        }
                    }
                }
                c if (CMD_TERMINAL_PRESET_BASE
                    ..CMD_TERMINAL_PRESET_BASE + CMD_TERMINAL_PRESET_COUNT)
                    .contains(&c) =>
                {
                    let idx = (c - CMD_TERMINAL_PRESET_BASE) as usize;
                    if let Some(&preset) = launcher::TerminalPreset::ALL.get(idx) {
                        with_app(|app| {
                            app.terminal_preset = preset;
                            app.terminal_wt_profile = eff_term.wt_profile.clone().unwrap_or_default();
                            app.terminal_new_window = eff_term.wt_new_window;
                            app.terminal_keep_open = eff_term.keep_shell_open;
                            app.sync_terminal_prefs_to_file_if_exists(None);
                            app.persist_and_sync(hwnd);
                        });
                    }
                }
                CMD_TERMINAL_WT_PROFILE_AUTO => {
                    with_app(|app| {
                        app.terminal_preset = eff_term.preset;
                        app.terminal_wt_profile.clear();
                        app.terminal_new_window = eff_term.wt_new_window;
                        app.terminal_keep_open = eff_term.keep_shell_open;
                        app.sync_terminal_prefs_to_file_if_exists(None);
                        app.persist_and_sync(hwnd);
                    });
                }
                c if (CMD_TERMINAL_WT_PROFILE_BASE
                    ..CMD_TERMINAL_WT_PROFILE_BASE + MAX_TERMINAL_MENU_PROFILES as u32)
                    .contains(&c) =>
                {
                    let idx = (c - CMD_TERMINAL_WT_PROFILE_BASE) as usize;
                    if let Some(wp) = wt_profiles.get(idx) {
                        with_app(|app| {
                            let next_preset = if matches!(
                                eff_term.preset,
                                launcher::TerminalPreset::WtPwsh | launcher::TerminalPreset::WtDirect
                            ) {
                                eff_term.preset
                            } else {
                                launcher::TerminalPreset::WtPwsh
                            };
                            app.terminal_preset = next_preset;
                            app.terminal_wt_profile = wp.name.clone();
                            app.terminal_new_window = eff_term.wt_new_window;
                            app.terminal_keep_open = eff_term.keep_shell_open;
                            app.sync_terminal_prefs_to_file_if_exists(None);
                            app.persist_and_sync(hwnd);
                        });
                    }
                }
                CMD_TERMINAL_TOGGLE_NEW_WIN => {
                    with_app(|app| {
                        app.terminal_preset = eff_term.preset;
                        app.terminal_wt_profile = eff_term.wt_profile.clone().unwrap_or_default();
                        app.terminal_new_window = !eff_term.wt_new_window;
                        app.terminal_keep_open = eff_term.keep_shell_open;
                        app.sync_terminal_prefs_to_file_if_exists(eff_term.active_profile.as_deref());
                        app.persist_and_sync(hwnd);
                    });
                }
                CMD_TERMINAL_TOGGLE_KEEP_OPEN => {
                    with_app(|app| {
                        app.terminal_preset = eff_term.preset;
                        app.terminal_wt_profile = eff_term.wt_profile.clone().unwrap_or_default();
                        app.terminal_new_window = eff_term.wt_new_window;
                        app.terminal_keep_open = !eff_term.keep_shell_open;
                        app.sync_terminal_prefs_to_file_if_exists(eff_term.active_profile.as_deref());
                        app.persist_and_sync(hwnd);
                    });
                }
                CMD_TERMINAL_OPEN_CONFIG => {
                    let exe_dir = std::env::current_exe()
                        .ok()
                        .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
                    let res = match exe_dir {
                        Some(dir) => launcher::ensure_default_terminal_json(&dir, &eff_term)
                            .and_then(|path| launcher::open_file_in_shell(hwnd, &path)),
                        None => Err("无法定位程序目录，无法生成 terminal.json".to_string()),
                    };
                    if let Err(err) = res {
                        with_app(|app| {
                            if app.notifications_enabled {
                                if let Some(tray) = &app.tray {
                                    tray.show_balloon("Gauge", &err, false, true);
                                }
                            }
                        });
                    }
                }
                CMD_TOGGLE_TRAY_HOVER => {
                    let restored_top = with_app(|app| {
                        app.tray_hover_mode = !app.tray_hover_mode;
                        app.hide_tray_hover_flyout();
                        if !app.tray_hover_mode {
                            app.pill_visible = true;
                            app.fullscreen_hidden = false;
                            app.pill_renderer.invalidate_position();
                        }
                        app.tray_pin_retries = 6;
                        app.sync_tray_taskbar_pin();
                        app.apply_pill_visibility();
                        app.sync_tray_and_alerts();
                        app.persist_and_sync(hwnd);
                        (!app.tray_hover_mode, app.topmost)
                    });
                    if let Some((true, top)) = restored_top {
                        set_pill_topmost_safe(top, false);
                    }
                    handled_topmost = true;
                }
                CMD_TOGGLE_PILL_VISIBLE => {
                    let restored_top = with_app(|app| {
                        if app.tray_hover_mode {
                            app.tray_hover_mode = false;
                            app.hide_tray_hover_flyout();
                            app.pill_visible = true;
                            app.fullscreen_hidden = false;
                            app.pill_renderer.invalidate_position();
                            app.tray_pin_retries = 6;
                            app.sync_tray_taskbar_pin();
                        } else {
                            app.pill_visible = !app.pill_visible;
                            if app.pill_visible {
                                app.fullscreen_hidden = false;
                            }
                        }
                        app.apply_pill_visibility();
                        app.sync_tray_and_alerts();
                        app.persist_and_sync(hwnd);
                        (app.pill_visible, app.topmost)
                    });
                    if let Some((true, top)) = restored_top {
                        set_pill_topmost_safe(top, false);
                    }
                    handled_topmost = true;
                }
                CMD_REFRESH => {
                    with_app(|app| app.refresh_tokens(true));
                }
                CMD_TOGGLE_LIGHT => {
                    let dh = with_app(|app| {
                        app.light_theme = !app.light_theme;
                        app.redraw_pill();
                        app.persist_and_sync(hwnd);
                        app.invalidate_dashboard();
                        app.dash_hwnd.and_then(|h| app.take_pending_win11_frame().map(|f| (h, f)))
                    })
                    .flatten();
                    if let Some((dh, (is_dark, caption_colorref))) = dh {
                        apply_win11_frame(dh, is_dark, caption_colorref);
                    }
                }
                CMD_TOGGLE_TOPMOST => {
                    set_pill_topmost_safe(!topmost, true);
                    handled_topmost = true;
                }
                CMD_TOGGLE_HIDE_FULLSCREEN => {
                    with_app(|app| {
                        app.hide_on_fullscreen = !app.hide_on_fullscreen;
                        app.fullscreen_probe.invalidate();
                        if !app.hide_on_fullscreen && app.fullscreen_hidden {
                            app.fullscreen_hidden = false;
                            app.apply_pill_visibility();
                        }
                        app.sync_timers();
                        app.persist_and_sync(hwnd);
                    });
                }
                CMD_TOGGLE_NOTIFICATIONS => {
                    with_app(|app| {
                        app.notifications_enabled = !app.notifications_enabled;
                        app.persist_and_sync(hwnd);
                    });
                }
                CMD_TOGGLE_AUTOSTART => {
                    if !with_app(|app| app.demo_mode).unwrap_or(false) {
                        let _ = set_autostart_enabled(!autostart);
                    }
                }
                CMD_TOGGLE_HUMAN => {
                    with_app(|app| {
                        app.human = !app.human;
                        app.redraw_pill();
                        app.persist_and_sync(hwnd);
                        app.invalidate_dashboard();
                    });
                }
                CMD_TOGGLE_PRIVACY => {
                    with_app(|app| {
                        app.privacy_mode = !app.privacy_mode;
                        if app.privacy_mode {
                            if let Some(dh) = app.dash_hwnd {
                                app.cancel_search_debounce(dh);
                            }
                        }
                        if let Some(view) = &mut app.dash_view {
                            view.privacy_mode = app.privacy_mode;
                            if app.privacy_mode {
                                view.search_query.clear();
                            }
                        }
                        if app.privacy_mode {
                            app.pricing_edits.set_search_text("");
                        }
                        app.persist_and_sync(hwnd);
                        app.invalidate_dashboard();
                    });
                }
                CMD_REDOCK => {
                    with_app(|app| {
                        let left_hover = app.tray_hover_mode;
                        app.tray_hover_mode = false;
                        app.hide_tray_hover_flyout();
                        if left_hover {
                            app.tray_pin_retries = 6;
                            app.sync_tray_taskbar_pin();
                        }
                        app.dock_anchor = DockAnchor::BottomRight;
                        app.top_peek_expanded = false;
                        app.top_peek_leave_since = None;
                        if !app.pill_hwnd.0.is_null() {
                            unsafe {
                                let _ = KillTimer(app.pill_hwnd, TIMER_TOP_AUTO_HIDE);
                            }
                        }
                        app.pill_visible = true;
                        app.fullscreen_hidden = false;
                        app.custom_pos = None;
                        app.pill_renderer.invalidate_position();
                        let redrew = app.apply_pill_visibility();
                        if !redrew {
                            app.redraw_pill();
                        }
                        app.sync_tray_and_alerts();
                        app.sync_timers();
                        app.persist_and_sync(hwnd);
                    });
                    if topmost {
                        set_pill_topmost_safe(true, false);
                        handled_topmost = true;
                    }
                }
                c if (CMD_DOCK_ANCHOR_BASE..CMD_DOCK_ANCHOR_BASE + CMD_DOCK_ANCHOR_COUNT)
                    .contains(&c) =>
                {
                    let idx = (c - CMD_DOCK_ANCHOR_BASE) as usize;
                    if let Some(&anchor) = DockAnchor::ALL.get(idx) {
                        with_app(|app| {
                            let left_hover = app.tray_hover_mode;
                            app.tray_hover_mode = false;
                            app.hide_tray_hover_flyout();
                            if left_hover {
                                app.tray_pin_retries = 6;
                                app.sync_tray_taskbar_pin();
                            }
                            app.dock_anchor = anchor;
                            app.custom_pos = None;
                            app.pill_visible = true;
                            app.fullscreen_hidden = false;
                            app.pill_renderer.invalidate_position();
                            if anchor.is_top() && app.top_auto_hide {
                                // Briefly show the newly docked top capsule before auto-collapsing.
                                app.top_peek_expanded = true;
                                app.top_peek_leave_since = None;
                                if !app.pill_hwnd.0.is_null() {
                                    set_coalesced_timer(app.pill_hwnd, TIMER_TOP_AUTO_HIDE, 125, 25);
                                }
                            } else {
                                app.top_peek_expanded = false;
                                app.top_peek_leave_since = None;
                                if !app.pill_hwnd.0.is_null() {
                                    unsafe {
                                        let _ = KillTimer(app.pill_hwnd, TIMER_TOP_AUTO_HIDE);
                                    }
                                }
                            }
                            let redrew = app.apply_pill_visibility();
                            if !redrew {
                                app.redraw_pill();
                            }
                            app.sync_tray_and_alerts();
                            app.sync_timers();
                            app.persist_and_sync(hwnd);
                        });
                        if topmost {
                            set_pill_topmost_safe(true, false);
                            handled_topmost = true;
                        }
                    }
                }
                CMD_TOGGLE_TOP_AUTO_HIDE => {
                    with_app(|app| {
                        app.top_auto_hide = !app.top_auto_hide;
                        if app.top_auto_hide {
                            let left_hover = app.tray_hover_mode;
                            app.tray_hover_mode = false;
                            app.hide_tray_hover_flyout();
                            if left_hover {
                                app.tray_pin_retries = 6;
                                app.sync_tray_taskbar_pin();
                            }
                            app.pill_visible = true;
                            app.fullscreen_hidden = false;
                            let scale = (app.pill_dpi / 96.0).max(0.5);
                            let sh = app.pill_renderer.shadow_px();
                            let work = get_work_area(app.monitor_index);
                            if !is_pill_top_docked(work, app.dock_anchor, app.custom_pos, sh, scale)
                            {
                                // Auto-dock to TopCenter so toggling top auto-hide gives instant feedback.
                                app.dock_anchor = DockAnchor::TopCenter;
                                app.custom_pos = None;
                            }
                            app.top_peek_expanded = true;
                            app.top_peek_leave_since = None;
                            if !app.pill_hwnd.0.is_null() {
                                set_coalesced_timer(app.pill_hwnd, TIMER_TOP_AUTO_HIDE, 125, 25);
                            }
                        } else {
                            app.top_peek_expanded = false;
                            app.top_peek_leave_since = None;
                            if !app.pill_hwnd.0.is_null() {
                                unsafe {
                                    let _ = KillTimer(app.pill_hwnd, TIMER_TOP_AUTO_HIDE);
                                }
                            }
                        }
                        app.pill_renderer.invalidate_position();
                        let redrew = app.apply_pill_visibility();
                        if !redrew {
                            app.redraw_pill();
                        }
                        app.sync_tray_and_alerts();
                        app.sync_timers();
                        app.persist_and_sync(hwnd);
                    });
                    if topmost {
                        set_pill_topmost_safe(true, false);
                        handled_topmost = true;
                    }
                }
                CMD_OPEN_CONFIG_DIR => {
                    let dir_str = std::env::current_exe()
                        .ok()
                        .and_then(|p| p.parent().map(|d| d.to_string_lossy().into_owned()));
                    if let Some(dir) = dir_str {
                        let _ = launcher::open_workspace_folder(hwnd, &dir);
                    }
                }
                CMD_QUIT => {
                    with_app(|app| {
                        app.dir_watcher.take();
                        app.shutdown_scanner_and_flush();
                        if let Some(tray) = &mut app.tray {
                            tray.remove();
                        }
                    });
                    destroy_dashboard_safe();
                    unsafe {
                        PostQuitMessage(0);
                    }
                    handled_topmost = true;
                }
                CMD_PILL_ITEMS_RESET => {
                    with_app(|app| {
                        app.pill_items = PILL_ITEMS_DEFAULT;
                        app.pill_renderer.invalidate_position();
                        app.redraw_pill();
                        app.sync_timers();
                        app.persist_and_sync(hwnd);
                    });
                }
                c if (CMD_PILL_ITEM_BASE..CMD_PILL_ITEM_BASE + CMD_PILL_ITEM_COUNT)
                    .contains(&c) =>
                {
                    let bit = 1u32 << (c - CMD_PILL_ITEM_BASE);
                    with_app(|app| {
                        let next = (app.pill_items ^ bit) & PILL_ITEMS_ALL_MASK;
                        if next != 0 {
                            app.pill_items = next;
                            app.pill_renderer.invalidate_position();
                            app.redraw_pill();
                            app.sync_timers();
                            app.persist_and_sync(hwnd);
                        }
                    });
                }
                c if (CMD_MONITOR_BASE..CMD_MONITOR_BASE + CMD_MONITOR_MAX_COUNT).contains(&c) => {
                    with_app(|app| {
                        app.monitor_index = (c - CMD_MONITOR_BASE) as usize;
                        app.custom_pos = None;
                        app.pill_renderer.invalidate_position();
                        app.redraw_pill();
                        app.persist_and_sync(hwnd);
                    });
                    if topmost {
                        set_pill_topmost_safe(true, false);
                        handled_topmost = true;
                    }
                }
                _ => {}
            }
        }
        if !handled_topmost {
            ensure_pill_topmost_if_needed(true);
        }
    } else {
        with_app(|app| app.pill_menu_open = false);
    }
}
