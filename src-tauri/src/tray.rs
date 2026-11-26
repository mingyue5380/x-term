//! 系统托盘（关闭到托盘）。
//!
//! 开启设置项 `closeToTray` 时，窗口关闭按钮不再退出程序，而是隐藏到托盘
//! （终端/数据库连接保持），托盘菜单提供「显示主窗口」与「退出 X-Term」。
//!
//! 托盘图标按设置动态创建/移除（[`sync`] 幂等）：
//! - 启动时由 `lib.rs` setup 按已保存设置同步；
//! - 保存设置（`settings_save`）与备份导入后再次同步，多开/换机导入都能生效。
//!
//! 「退出」不在 Rust 侧直接 `exit`：先发事件给前端，由前端还原窗口、走既有
//! 的退出确认（有活动会话时）并在 destroy 前冲刷 AI 对话的防抖写盘。

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager};

/// 托盘图标 id（创建/移除/前端探测可用性都按此查找）。
pub const TRAY_ID: &str = "x-term-tray";

/// 前端监听事件：托盘菜单点击了「退出 X-Term」。
pub const EVENT_QUIT_REQUESTED: &str = "tray-quit-requested";

const MENU_SHOW: &str = "show-main-window";
const MENU_QUIT: &str = "quit";

/// 显示并聚焦主窗口（托盘左键 / 菜单「显示主窗口」）。
pub fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// 按设置创建/移除托盘图标。幂等：重复调用不会产生重复图标。
///
/// 创建与销毁都必须在主线程（Windows 消息循环）。`sync` 多在阻塞线程池上被调用
/// （保存设置 / 备份导入），所以创建也回主线程派发。
///
/// 历史缺陷（2026-11-26 审查 P1）：此前只有移除回主线程，在设置里打开"关闭到
/// 托盘"时图标建在阻塞线程池的线程上——那条线程不泵消息，托盘点击和菜单都没有
/// 反应，而 `tray_is_active` 仍为 true，前端据此把窗口藏起来后再也唤不回。
pub fn sync(app: &AppHandle, enabled: bool) {
    if enabled {
        if app.tray_by_id(TRAY_ID).is_none() {
            let handle = app.clone();
            if let Err(e) = app.run_on_main_thread(move || {
                // 回到主线程时可能已被别的调用创建，再查一次。
                if handle.tray_by_id(TRAY_ID).is_none() {
                    match build_tray(&handle) {
                        Ok(true) => log::info!("[tray] 托盘图标已创建"),
                        Ok(false) => {} // 图标不可用，已在 build_tray 内记日志
                        Err(e) => log::error!("[tray] 创建托盘图标失败: {e}"),
                    }
                }
            }) {
                log::error!("[tray] 派发托盘创建任务失败: {e}");
            }
        }
    } else if let Some(tray) = app.remove_tray_by_id(TRAY_ID) {
        // 托盘销毁需与创建同线程（Windows 消息循环），回主线程 drop。
        let _ = app.run_on_main_thread(move || drop(tray));
        log::info!("[tray] 托盘图标已移除");
    }
}

/// 构建托盘图标；返回 `Ok(false)` 表示缺少应用图标而无法创建。
fn build_tray(app: &AppHandle) -> tauri::Result<bool> {
    let Some(icon) = app.default_window_icon().cloned() else {
        // 没有图标的托盘项在 Windows 上不可见，宁可不创建（前端探测到托盘不可用
        // 会退回普通关闭流程，不会把窗口藏起来却无法恢复）。
        log::error!("[tray] 无法获取应用图标，跳过托盘图标创建（关闭到托盘不可用）");
        return Ok(false);
    };

    let show = MenuItem::with_id(app, MENU_SHOW, "显示主窗口", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, MENU_QUIT, "退出 X-Term", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;

    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip("X-Term")
        .menu(&menu)
        // 左键留给「还原窗口」，菜单走右键（Windows 习惯）。
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            MENU_SHOW => show_main_window(app),
            MENU_QUIT => request_quit(app),
            other => log::warn!("[tray] 未知菜单项: {other}"),
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;

    Ok(true)
}

/// 托盘「退出」：转交前端走统一退出流程（退出确认 + AI 对话落盘）。
fn request_quit(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        // 窗口已销毁（前端不可用）：没有可在前端保存的状态，直接退出。
        app.exit(0);
        return;
    };
    if let Err(e) = window.emit(EVENT_QUIT_REQUESTED, ()) {
        // 事件发不出去（webview 异常）时兜底退出，避免菜单点了没反应。
        log::error!("[tray] 发送退出请求失败，直接退出: {e}");
        app.exit(0);
    }
}
