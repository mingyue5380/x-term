//! 全局设置命令。

use tauri::{Emitter, Manager, State};

use crate::config::Settings;
use crate::error::AppResult;
use crate::state::AppState;

/// 读取设置。
///
/// async：缓存未命中时同步读盘 + 反序列化，放阻塞线程池（同步命令在主线程
/// 执行，磁盘慢/杀软扫描时会冻结整个 UI）。
///
/// 返回给前端的这份副本同时记为**基线**：之后 `settings_save` 用它做三方合并，
/// 多开时保留另一实例的修改（见 [`crate::config::merge_settings_on_save`]）。
#[tauri::command]
pub async fn settings_load(state: State<'_, AppState>) -> AppResult<Settings> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let settings = crate::config::settings_load_inner(&state)?;
        crate::config::settings_mark_base(&state, &settings);
        Ok(settings)
    })
    .await
    .map_err(|e| crate::error::AppError::Ssh(format!("设置读取任务失败: {}", e)))?
}

/// 保存设置，返回**实际落盘的合并结果**。
///
/// 写盘前先做**三方合并**（基线 / 本次提交 / 磁盘最新）：本实例没改过的字段
/// 沿用磁盘，避免多开时把另一实例的修改整份覆盖掉。返回值可能不等于入参，
/// 前端会把它回灌到 store——前后端基线保持一致后，"把设置改回原值"才能被
/// 正确识别成本实例的一次修改（否则会被磁盘上的中间值覆盖）。
///
/// async：磁盘写（原子替换）放阻塞线程池，避免主线程同步写盘卡 UI。
#[tauri::command]
pub async fn settings_save(
    settings: Settings,
    state: State<'_, AppState>,
) -> AppResult<Settings> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let path = state
            .settings_path
            .as_path()
            .join(crate::config::SETTINGS_FILENAME);
        // 审计：关键设置项（AI 运行模式、审计开关等）变更前后要对比，旧值必须在
        // 写盘之前取。
        let before = crate::config::settings_load_from_disk(&state).ok();
        let merged = crate::config::merge_settings_on_save(&state, &settings);
        crate::storage::json_store::write_json(&path, &merged)?;
        if let Some(before) = before {
            crate::audit::record_settings_changes(&state, &before, &merged);
        }
        // 基线推进到"已写盘的内容"：前端会把本函数的返回值应用到内存副本，
        // 之后 mine 与 base 始终同源，合并判据才成立。
        crate::config::settings_mark_base(&state, &merged);
        // 缓存失效：后续建连/工具读到新设置。
        crate::config::settings_invalidate_cache(&state);
        // 关闭到托盘即时生效：开启时补建托盘图标，关闭时移除（幂等）。
        crate::tray::sync(&state.app, merged.close_to_tray);
        // 多窗口：每个窗口的 settings store 是独立副本，通知其它窗口重新加载
        // （主题、字体、侧栏宽度等即时生效）。
        let _ = state.app.emit(crate::windows::EVENT_SETTINGS_CHANGED, ());
        Ok(merged)
    })
    .await
    .map_err(|e| crate::error::AppError::Ssh(format!("设置保存任务失败: {}", e)))?
}
