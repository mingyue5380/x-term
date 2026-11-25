//! 网络工具命令：端口扫描与远程抓包。
//!
//! `start` 命令只做参数校验/资源预创建并立即返回，实际任务在后台跑；
//! 进度与结果通过 `network:*` 事件推送，`cancel/stop` 置取消令牌。

use tauri::{AppHandle, State};
use tokio_util::sync::CancellationToken;

use crate::error::{AppError, AppResult};
use crate::events::{self, NetworkScanDoneEvent, NETWORK_SCAN_DONE};
use crate::network::{capture, scan, CaptureParams, ScanParams};
use crate::state::AppState;

/// 启动端口扫描。`scan_id` 由前端生成，事件按该 id 关联。
#[tauri::command]
pub async fn network_scan_start(
    params: ScanParams,
    scan_id: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> AppResult<()> {
    params.validate()?;
    if scan_id.trim().is_empty() {
        return Err(AppError::InvalidInput("扫描任务 id 不能为空".into()));
    }
    let token = CancellationToken::new();
    {
        let mut map = state.network_scans.lock();
        if map.contains_key(&scan_id) {
            return Err(AppError::InvalidInput("同名扫描任务已存在".into()));
        }
        map.insert(scan_id.clone(), token.clone());
    }

    let app_task = app.clone();
    let state_task = state.inner().clone();
    tauri::async_runtime::spawn(async move {
        let (results, cancelled, error) = match scan::run_scan(
            params,
            scan_id.clone(),
            token,
            app_task.clone(),
            state_task.clone(),
        )
        .await
        {
            Ok(run) => (run.results, run.cancelled, None),
            Err(e) => (Vec::new(), false, Some(e.to_string())),
        };
        events::emit(
            &app_task,
            NETWORK_SCAN_DONE,
            NetworkScanDoneEvent {
                scan_id: scan_id.clone(),
                results,
                cancelled,
                error,
            },
        );
        state_task.network_scans.lock().remove(&scan_id);
    });
    Ok(())
}

/// 取消端口扫描（幂等：任务已结束也返回成功）。
#[tauri::command]
pub async fn network_scan_cancel(scan_id: String, state: State<'_, AppState>) -> AppResult<()> {
    let token = state.network_scans.lock().get(&scan_id).cloned();
    if let Some(token) = token {
        token.cancel();
    }
    Ok(())
}

/// 启动远程抓包。会先创建/截断本地 pcap 文件（路径错误立即返回）。
#[tauri::command]
pub async fn network_capture_start(
    params: CaptureParams,
    capture_id: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> AppResult<()> {
    params.validate()?;
    if capture_id.trim().is_empty() {
        return Err(AppError::InvalidInput("抓包任务 id 不能为空".into()));
    }
    if state.network_captures.lock().contains_key(&capture_id) {
        return Err(AppError::InvalidInput("同名抓包任务已存在".into()));
    }

    // 用户通过保存对话框选择路径；这里同步创建，权限/目录问题直接反馈给前端。
    let file = tokio::fs::File::create(&params.local_path)
        .await
        .map_err(|e| {
            AppError::Storage(format!(
                "创建 pcap 文件失败（{}）: {}",
                params.local_path, e
            ))
        })?;

    let token = CancellationToken::new();
    {
        let mut map = state.network_captures.lock();
        if map.insert(capture_id.clone(), token.clone()).is_some() {
            return Err(AppError::InvalidInput("同名抓包任务已存在".into()));
        }
    }

    let app_task = app.clone();
    let state_task = state.inner().clone();
    tauri::async_runtime::spawn(async move {
        capture::run_capture(params, capture_id, file, token, state_task, app_task).await;
    });
    Ok(())
}

/// 停止抓包（幂等）：后台任务收到信号后发 SIGINT、flush pcap 并推送 stopped 状态。
#[tauri::command]
pub async fn network_capture_stop(capture_id: String, state: State<'_, AppState>) -> AppResult<()> {
    let token = state.network_captures.lock().get(&capture_id).cloned();
    if let Some(token) = token {
        token.cancel();
    }
    Ok(())
}
