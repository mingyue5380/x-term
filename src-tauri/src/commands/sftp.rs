//! SFTP 文件操作命令。
//!
//! 所有命令都通过 `sftpId`（由 [`crate::commands::session::open_sftp_for_session`]
//! 返回）定位一个已打开的 SFTP 会话。
//!
//! 下载/上传是异步长任务，进度通过 [`crate::events::TRANSFER_PROGRESS`] 事件
//! 实时推送到前端；完成或失败时分别 emit [`crate::events::TRANSFER_DONE`] /
//! [`crate::events::TRANSFER_ERROR`]。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};

use crate::error::{AppError, AppResult};
use crate::events::{
    self, TransferDoneEvent, TransferErrorEvent, TransferProgressEvent, TRANSFER_DONE,
    TRANSFER_ERROR, TRANSFER_PROGRESS,
};
use crate::ssh::sftp::{FileEntry, FileMeta};
use crate::state::AppState;

/// 列出远程目录内容。
#[tauri::command]
pub async fn sftp_list(
    sftp_id: String,
    path: String,
    state: State<'_, AppState>,
) -> AppResult<Vec<FileEntry>> {
    let sftp = state
        .sftp_sessions
        .lock()
        .get(&sftp_id)
        .map(|(s, _)| s.clone());
    let sftp = sftp.ok_or_else(|| AppError::NotFound(format!("SFTP 会话 {} 不存在", sftp_id)))?;
    sftp.list_dir(&path).await
}

/// 获取远程文件元信息。
#[tauri::command]
pub async fn sftp_stat(
    sftp_id: String,
    path: String,
    state: State<'_, AppState>,
) -> AppResult<FileMeta> {
    let sftp = state
        .sftp_sessions
        .lock()
        .get(&sftp_id)
        .map(|(s, _)| s.clone());
    let sftp = sftp.ok_or_else(|| AppError::NotFound(format!("SFTP 会话 {} 不存在", sftp_id)))?;
    sftp.stat(&path).await
}

/// 获取远程会话的当前工作目录（绝对路径）。
///
/// SFTP 会话初始 cwd 是登录用户家目录，但路径可能只是相对的（"."）。
/// 通过 SSH_FXP_REALPATH 解析成绝对路径，前端在连接后据此统一用绝对路径
/// 导航（面包屑 / 上级目录计算依赖绝对路径）。
#[tauri::command]
pub async fn sftp_pwd(sftp_id: String, state: State<'_, AppState>) -> AppResult<String> {
    let sftp = state
        .sftp_sessions
        .lock()
        .get(&sftp_id)
        .map(|(s, _)| s.clone());
    let sftp = sftp.ok_or_else(|| AppError::NotFound(format!("SFTP 会话 {} 不存在", sftp_id)))?;
    sftp.cwd().await
}

/// `sftp_read` 的返回：远程文件开头部分的预览内容。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SftpReadResult {
    /// 解码后的文本（UTF-8，非法字节替换为 U+FFFD）；二进制文件为空串。
    content: String,
    /// 文件总大小（字节）。
    size: u64,
    /// 是否只读到了文件开头的一部分（文件超过 `maxBytes`）。
    truncated: bool,
    /// 是否判定为二进制文件（已读部分含 NUL 字节）。
    binary: bool,
}

/// 预览读取的字节数上限：前端传入再大的 `maxBytes` 也按它截断，避免一次读进过多内存。
const SFTP_READ_MAX_BYTES: usize = 4 * 1024 * 1024;

/// 读取远程文件的开头部分用于预览（终端页「文件树」的只读查看，不落盘）。
///
/// `maxBytes` 缺省 256 KiB。截断可能切在多字节字符中间，此时文本末尾会出现
/// 一个替换符，属预期行为。
#[tauri::command]
pub async fn sftp_read(
    sftp_id: String,
    path: String,
    max_bytes: Option<usize>,
    state: State<'_, AppState>,
) -> AppResult<SftpReadResult> {
    let sftp = state
        .sftp_sessions
        .lock()
        .get(&sftp_id)
        .map(|(s, _)| s.clone());
    let sftp = sftp.ok_or_else(|| AppError::NotFound(format!("SFTP 会话 {} 不存在", sftp_id)))?;
    let max_bytes = max_bytes.unwrap_or(256 * 1024).clamp(1, SFTP_READ_MAX_BYTES);
    let (bytes, size, truncated) = sftp.read_prefix(&path, max_bytes).await?;
    let (content, binary) = decode_preview(&bytes);
    Ok(SftpReadResult {
        content,
        size,
        truncated,
        binary,
    })
}

/// 把读到的字节转成预览文本：含 NUL 字节判定为二进制文件（不返回内容）；
/// 否则按 UTF-8 解码——GBK 等其它编码的文件会出现替换符，但 ASCII 部分仍可读。
fn decode_preview(bytes: &[u8]) -> (String, bool) {
    if bytes.contains(&0) {
        (String::new(), true)
    } else {
        (String::from_utf8_lossy(bytes).into_owned(), false)
    }
}

/// 创建远程目录。
#[tauri::command]
pub async fn sftp_mkdir(
    sftp_id: String,
    path: String,
    state: State<'_, AppState>,
) -> AppResult<()> {
    let sftp = state
        .sftp_sessions
        .lock()
        .get(&sftp_id)
        .map(|(s, _)| s.clone());
    let sftp = sftp.ok_or_else(|| AppError::NotFound(format!("SFTP 会话 {} 不存在", sftp_id)))?;
    sftp.mkdir(&path).await
}

/// 重命名远程文件/目录。
#[tauri::command]
pub async fn sftp_rename(
    sftp_id: String,
    oldpath: String,
    newpath: String,
    state: State<'_, AppState>,
) -> AppResult<()> {
    let sftp = state
        .sftp_sessions
        .lock()
        .get(&sftp_id)
        .map(|(s, _)| s.clone());
    let sftp = sftp.ok_or_else(|| AppError::NotFound(format!("SFTP 会话 {} 不存在", sftp_id)))?;
    sftp.rename(&oldpath, &newpath).await
}

/// 删除远程文件或空目录。
#[tauri::command]
pub async fn sftp_remove(
    sftp_id: String,
    path: String,
    is_dir: bool,
    state: State<'_, AppState>,
) -> AppResult<()> {
    let sftp = state
        .sftp_sessions
        .lock()
        .get(&sftp_id)
        .map(|(s, _)| s.clone());
    let sftp = sftp.ok_or_else(|| AppError::NotFound(format!("SFTP 会话 {} 不存在", sftp_id)))?;
    if is_dir {
        sftp.remove_dir(&path).await
    } else {
        sftp.remove_file(&path).await
    }
}

/// 下载任务参数。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadParams {
    pub sftp_id: String,
    pub remote_path: String,
    pub local_path: String,
    /// 前端分配的任务 id，用于匹配进度事件。
    pub task_id: String,
}

/// 下载远程文件到本地（异步任务，进度通过事件推送）。
#[tauri::command]
pub async fn sftp_download(
    params: DownloadParams,
    state: State<'_, AppState>,
    app: AppHandle,
) -> AppResult<()> {
    let sftp = state
        .sftp_sessions
        .lock()
        .get(&params.sftp_id)
        .map(|(s, _)| s.clone());
    let sftp =
        sftp.ok_or_else(|| AppError::NotFound(format!("SFTP 会话 {} 不存在", params.sftp_id)))?;
    let local = PathBuf::from(&params.local_path);
    let task_id = params.task_id.clone();
    let app_for_progress = app.clone();

    // 注册取消标志（前端 sftp_transfer_cancel 置位）；无论结果如何都移除。
    let cancel = crate::ssh::sftp::CancelFlag::default();
    state
        .sftp_transfers
        .lock()
        .insert(task_id.clone(), cancel.clone());

    let result = sftp
        .download(
            &params.remote_path,
            &local,
            {
                let throttle = events::ProgressThrottle::new();
                std::sync::Arc::new(move |transferred, total| {
                    if !throttle.allow(transferred >= total) {
                        return;
                    }
                    events::emit(
                        &app_for_progress,
                        TRANSFER_PROGRESS,
                        TransferProgressEvent {
                            task_id: task_id.clone(),
                            transferred,
                            total,
                            speed: 0,
                        },
                    );
                }) as crate::file_backend::ProgressCb
            },
            cancel,
        )
        .await;

    state.sftp_transfers.lock().remove(&params.task_id);
    audit_transfer(
        state.inner(),
        "download",
        &params.remote_path,
        &params.local_path,
        &result,
    );

    // 用户取消：前端已本地置 cancelled，不再 emit error（避免把"已取消"
    // 显示成"失败"）。
    if matches!(result, Ok(crate::ssh::sftp::TransferOutcome::Cancelled)) {
        return Ok(());
    }

    match result {
        // 取消已在上方提前 return，这里只会是完成或失败。
        Ok(crate::ssh::sftp::TransferOutcome::Cancelled) => unreachable!("取消已提前返回"),
        Ok(crate::ssh::sftp::TransferOutcome::Completed) => {
            events::emit(
                &app,
                TRANSFER_DONE,
                TransferDoneEvent {
                    task_id: params.task_id,
                    transferred: 0,
                    total: 0,
                },
            );
            Ok(())
        }
        Err(e) => {
            events::emit(
                &app,
                TRANSFER_ERROR,
                TransferErrorEvent {
                    task_id: params.task_id,
                    message: e.to_string(),
                },
            );
            Err(e)
        }
    }
}

/// 上传任务参数。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadParams {
    pub sftp_id: String,
    pub local_path: String,
    pub remote_path: String,
    pub task_id: String,
}

/// 上传本地文件到远程（异步任务，进度通过事件推送）。
#[tauri::command]
pub async fn sftp_upload(
    params: UploadParams,
    state: State<'_, AppState>,
    app: AppHandle,
) -> AppResult<()> {
    let sftp = state
        .sftp_sessions
        .lock()
        .get(&params.sftp_id)
        .map(|(s, _)| s.clone());
    let sftp =
        sftp.ok_or_else(|| AppError::NotFound(format!("SFTP 会话 {} 不存在", params.sftp_id)))?;
    let local = PathBuf::from(&params.local_path);
    let task_id = params.task_id.clone();
    let app_for_progress = app.clone();

    // 注册取消标志（与 sftp_download 相同语义）。
    let cancel = crate::ssh::sftp::CancelFlag::default();
    state
        .sftp_transfers
        .lock()
        .insert(task_id.clone(), cancel.clone());

    let result = sftp
        .upload(
            &local,
            &params.remote_path,
            {
                let throttle = events::ProgressThrottle::new();
                std::sync::Arc::new(move |transferred, total| {
                    if !throttle.allow(transferred >= total) {
                        return;
                    }
                    events::emit(
                        &app_for_progress,
                        TRANSFER_PROGRESS,
                        TransferProgressEvent {
                            task_id: task_id.clone(),
                            transferred,
                            total,
                            speed: 0,
                        },
                    );
                }) as crate::file_backend::ProgressCb
            },
            cancel,
        )
        .await;

    state.sftp_transfers.lock().remove(&params.task_id);
    audit_transfer(
        state.inner(),
        "upload",
        &params.remote_path,
        &params.local_path,
        &result,
    );

    if matches!(result, Ok(crate::ssh::sftp::TransferOutcome::Cancelled)) {
        return Ok(());
    }

    match result {
        // 取消已在上方提前 return，这里只会是完成或失败。
        Ok(crate::ssh::sftp::TransferOutcome::Cancelled) => unreachable!("取消已提前返回"),
        Ok(crate::ssh::sftp::TransferOutcome::Completed) => {
            events::emit(
                &app,
                TRANSFER_DONE,
                TransferDoneEvent {
                    task_id: params.task_id,
                    transferred: 0,
                    total: 0,
                },
            );
            Ok(())
        }
        Err(e) => {
            events::emit(
                &app,
                TRANSFER_ERROR,
                TransferErrorEvent {
                    task_id: params.task_id,
                    message: e.to_string(),
                },
            );
            Err(e)
        }
    }
}

/// 审计：一次 SFTP 传输的结局——完成 / 用户取消 / 失败都留痕（见 [`crate::audit`]）。
///
/// 目标是远端路径：传输审计关心的是"哪台机器上的哪个文件被拉下来 / 推上去"。
fn audit_transfer(
    state: &AppState,
    direction: &str,
    remote_path: &str,
    local_path: &str,
    result: &AppResult<crate::ssh::sftp::TransferOutcome>,
) {
    use crate::audit::{self, category, Event};
    use crate::ssh::sftp::TransferOutcome;
    let (verb, arrow) = if direction == "upload" {
        ("上传", "→")
    } else {
        ("下载", "←")
    };
    let summary = if direction == "upload" {
        format!("{verb} {local_path} {arrow} {remote_path}")
    } else {
        format!("{verb} {remote_path} {arrow} {local_path}")
    };
    let outcome = match result {
        Ok(TransferOutcome::Completed) => "ok",
        Ok(TransferOutcome::Cancelled) => "cancelled",
        Err(_) => "error",
    };
    audit::record(
        state,
        Event {
            category: category::SECURITY,
            source: "sftp".into(),
            action: format!("sftp_{direction}"),
            target: remote_path.to_string(),
            summary,
            detail: serde_json::json!({
                "remotePath": remote_path,
                "localPath": local_path,
                "error": result.as_ref().err().map(|e| e.to_string()),
            }),
            result: outcome,
            approval: None,
            duration_ms: None,
        },
    );
}

/// 取消一个进行中的 SFTP 传输任务（前端传输队列"取消"按钮触发）。
///
/// 置位取消标志后立即返回；传输循环在下一个块边界（≤64 KiB）退出并清理
/// 半截文件（下载删本地、上传删远端）。任务不存在（已完成/已取消）幂等
/// 返回 Ok。
#[tauri::command]
pub fn sftp_transfer_cancel(task_id: String, state: State<'_, AppState>) -> AppResult<()> {
    let flag = state.sftp_transfers.lock().get(&task_id).cloned();
    if let Some(flag) = flag {
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

/// 关闭 SFTP 会话（断开底层连接）。
#[tauri::command]
pub async fn sftp_close(sftp_id: String, state: State<'_, AppState>) -> AppResult<()> {
    let (_, handle) = state
        .sftp_sessions
        .lock()
        .remove(&sftp_id)
        .ok_or_else(|| AppError::NotFound(format!("SFTP 会话 {} 不存在", sftp_id)))?;
    use russh::Disconnect;
    // 必须加超时：russh 的 disconnect 通过会话任务的有界 channel 投递，底层
    // 连接"活着但卡死"时永久挂起——命令不返回、连接句柄被悬空 future 持有
    // （与 ssh/session.rs 的 DISCONNECT_TIMEOUT 同成因、同兜底）。
    if tokio::time::timeout(
        SFTP_DISCONNECT_TIMEOUT,
        handle.disconnect(Disconnect::ByApplication, "bye", "en"),
    )
    .await
    .is_err()
    {
        log::warn!(
            "sftp_close: disconnect 超过 {} 秒未完成（连接可能已卡死），放弃等待",
            SFTP_DISCONNECT_TIMEOUT.as_secs()
        );
    }
    Ok(())
}

/// SFTP 会话关闭的超时（见 `sftp_close`）。
const SFTP_DISCONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

#[cfg(test)]
mod tests {
    use super::decode_preview;

    #[test]
    fn utf8_text_passes_through() {
        let (content, binary) = decode_preview("worker_processes 4;\n".as_bytes());
        assert!(!binary);
        assert_eq!(content, "worker_processes 4;\n");
    }

    /// NUL 字节出现在开头之外也算二进制（可执行文件常有 ASCII 头）。
    #[test]
    fn nul_anywhere_means_binary() {
        let bytes = b"ELF\x02\x01\x01\x00rest";
        let (content, binary) = decode_preview(bytes);
        assert!(binary);
        assert!(content.is_empty());
    }

    /// 非 UTF-8 文本（如 GBK）不判为二进制：按有损解码，ASCII 部分保持可读。
    #[test]
    fn non_utf8_text_is_decoded_lossily() {
        // "cd " + GBK 编码的中文目录名
        let bytes = b"cd \xd6\xd0\xce\xc4\n";
        let (content, binary) = decode_preview(bytes);
        assert!(!binary);
        assert!(content.starts_with("cd "));
        assert!(content.contains('\u{FFFD}'));
        assert!(content.ends_with('\n'));
    }

    #[test]
    fn empty_file_is_empty_text() {
        let (content, binary) = decode_preview(b"");
        assert!(!binary);
        assert!(content.is_empty());
    }
}
