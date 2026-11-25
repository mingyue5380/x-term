//! 文件后端命令层（S3 / FTP / FTPS / SMB / NFS）。
//!
//! 持久化在 `file_accounts` 表；运行时连接（[`FileBackend`] trait 对象）保存在
//! [`AppState::file_backends`]，按 `backendId`（uuid）引用。凭据复用 `credentials`
//! 表：S3 用 `s3_credential`（AK/SK），FTP/FTPS/SMB 用 `file_credential`（密码），
//! NFS 无凭据（AUTH_SYS）。用户名直接存账号行（非机密）。
//!
//! 命令分三类：
//! - 账号 CRUD：`file_account_list / save / delete`
//! - 连接生命周期：`file_connect / file_pwd / file_disconnect`
//! - 文件操作：`file_list / file_stat / file_mkdir / file_rename / file_remove /
//!   file_download / file_upload`（下载/上传带进度事件，复用 transfer:* 事件）
//!
//! 范式参照 `commands/forward.rs` 与 `commands/sftp.rs`。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tauri::{AppHandle, Manager, State};

use crate::error::{AppError, AppResult};
use crate::events::{
    self, TransferDoneEvent, TransferErrorEvent, TransferProgressEvent, TRANSFER_DONE,
    TRANSFER_ERROR, TRANSFER_PROGRESS,
};
use crate::file_backend::ftp::{FtpBackend, FtpConfig};
use crate::file_backend::nfs::{NfsBackend, NfsConfig};
use crate::file_backend::s3::{S3Backend, S3Config};
use crate::file_backend::smb::{SmbBackend, SmbConfig};
use crate::file_backend::{FileBackend, FileEntry, FileMeta};
use crate::state::AppState;
use crate::storage::file_accounts_repo::{
    delete_file_account, fetch_file_password, fetch_s3_credential, get_file_account,
    list_file_accounts, upsert_file_account, FileAccount,
};

/// 连接建立超时（FTP 登录 / SMB 认证 / NFS 挂载）。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// 断开时优雅关闭的超时；超时后仅 drop（连接随最后一个 Arc 释放）。
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// 账号 CRUD
// ---------------------------------------------------------------------------

// 三条 CRUD 均 async + `spawn_blocking`：取连接（池耗尽等待上限 5s）+ SQLite
// 语句跑在主线程会冻结整个窗口。

/// 列出所有文件账号。
#[tauri::command]
pub async fn file_account_list(state: State<'_, AppState>) -> AppResult<Vec<FileAccount>> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        list_file_accounts(&conn)
    })
    .await
    .map_err(|e| AppError::Storage(format!("读取文件账号列表任务失败: {}", e)))?
}

/// 新增或更新文件账号（UPSERT）。
#[tauri::command]
pub async fn file_account_save(account: FileAccount, state: State<'_, AppState>) -> AppResult<()> {
    validate_account(&account)?;
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        upsert_file_account(&conn, &account)
    })
    .await
    .map_err(|e| AppError::Storage(format!("保存文件账号任务失败: {}", e)))?
}

/// 删除文件账号；同步断开该账号的运行时连接。
#[tauri::command]
pub async fn file_account_delete(id: String, state: State<'_, AppState>) -> AppResult<()> {
    let app = state.app.clone();
    let account_id = id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        delete_file_account(&conn, &id)
    })
    .await
    .map_err(|e| AppError::Storage(format!("删除文件账号任务失败: {}", e)))??;

    // 数据库删除已完成；运行时连接按 account_id 精确清理并优雅关闭。
    let backend = state
        .file_backends
        .lock()
        .remove(&account_id)
        .map(|(_, backend)| backend);
    if let Some(backend) = backend {
        let _ = tokio::time::timeout(CLOSE_TIMEOUT, backend.close()).await;
    }
    Ok(())
}

/// 账号字段的协议级校验（防止前端/MCP/导入写入不完整配置）。
fn validate_account(account: &FileAccount) -> AppResult<()> {
    if account.name.trim().is_empty() {
        return Err(AppError::InvalidInput("账号名称不能为空".into()));
    }
    match account.kind.as_str() {
        "s3" => {
            if account.endpoint.trim().is_empty() {
                return Err(AppError::InvalidInput("S3 Endpoint 不能为空".into()));
            }
            if account.bucket.trim().is_empty() {
                return Err(AppError::InvalidInput("S3 Bucket 不能为空".into()));
            }
        }
        "ftp" | "ftps" => {
            if account.host.trim().is_empty() {
                return Err(AppError::InvalidInput("FTP 主机不能为空".into()));
            }
        }
        "smb" => {
            if account.host.trim().is_empty() {
                return Err(AppError::InvalidInput("SMB 主机不能为空".into()));
            }
            if account.bucket.trim().is_empty() {
                return Err(AppError::InvalidInput("SMB 共享名不能为空".into()));
            }
        }
        "nfs" => {
            if account.host.trim().is_empty() {
                return Err(AppError::InvalidInput("NFS 主机不能为空".into()));
            }
            if !matches!(
                account.options.nfs_version.trim(),
                "" | "3" | "4.0" | "4.1" | "4.2"
            ) {
                return Err(AppError::InvalidInput(format!(
                    "不支持的 NFS 版本 `{}`（可选 3 / 4.0 / 4.1 / 4.2）",
                    account.options.nfs_version
                )));
            }
        }
        other => {
            return Err(AppError::InvalidInput(format!(
                "不支持的文件后端种类: {}",
                other
            )))
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 连接生命周期
// ---------------------------------------------------------------------------

/// 按账号构造具体协议后端。
///
/// 同一工厂同时服务于 `file_connect` 与后续可能的 MCP/AI 调用，避免每个入口
/// 各写一套 kind 分派与凭据解析。
pub(crate) async fn create_backend(
    state: &AppState,
    account: &FileAccount,
) -> AppResult<Arc<dyn FileBackend>> {
    match account.kind.as_str() {
        "s3" => {
            let cred_id = account.credential_id.as_ref().ok_or_else(|| {
                AppError::Auth(format!("文件账号 `{}` 缺少 credential_id", account.name))
            })?;
            let (access_key, secret_key) = {
                let vault = {
                    let guard = state.vault_read()?;
                    guard
                        .as_ref()
                        .ok_or_else(|| AppError::Auth("保险库未解锁".into()))?
                        .clone()
                };
                let conn = state.conn()?;
                fetch_s3_credential(&conn, cred_id, &vault)?
            };
            let config = S3Config {
                endpoint: account.endpoint.clone(),
                region: account.region.clone(),
                bucket: account.bucket.clone(),
                access_key,
                secret_key,
                path_style: account.path_style,
            };
            Ok(Arc::new(S3Backend::new(config)?))
        }
        "ftp" | "ftps" => {
            let password = read_file_password(state, account)?;
            let cfg = FtpConfig {
                host: account.host.clone(),
                port: account.port,
                username: account.username.clone(),
                password,
                base_path: account.base_path.clone(),
                secure: account.kind == "ftps",
                implicit_tls: account.options.implicit_tls,
                accept_invalid_certs: account.options.accept_invalid_certs,
            };
            Ok(Arc::new(FtpBackend::connect(cfg).await?))
        }
        "smb" => {
            let password = read_file_password(state, account)?;
            let cfg = SmbConfig {
                host: account.host.clone(),
                port: account.port,
                share: account.bucket.clone(),
                base_path: account.base_path.clone(),
                username: account.username.clone(),
                password,
                domain: account.options.domain.clone(),
            };
            Ok(Arc::new(SmbBackend::connect(cfg).await?))
        }
        "nfs" => {
            let cfg = NfsConfig {
                host: account.host.clone(),
                port: account.port,
                export_path: account.bucket.clone(),
                base_path: account.base_path.clone(),
                version: if account.options.nfs_version.trim().is_empty() {
                    "3".to_string()
                } else {
                    account.options.nfs_version.clone()
                },
                uid: account.options.uid,
                gid: account.options.gid,
                noresvport: account.options.noresvport,
                mount_port: account.options.mount_port,
            };
            Ok(Arc::new(NfsBackend::connect(cfg).await?))
        }
        other => Err(AppError::InvalidInput(format!(
            "不支持的文件后端种类: {}",
            other
        ))),
    }
}

/// 读取 FTP/FTPS/SMB 密码。
///
/// 用户名为空（匿名/来宾）时直接返回空密码，避免旧 credential 干扰；
/// 没有 credential_id 也按空密码处理（匿名 FTP / SMB 来宾）。
fn read_file_password(state: &AppState, account: &FileAccount) -> AppResult<String> {
    if account.username.trim().is_empty() {
        return Ok(String::new());
    }
    let Some(cred_id) = account.credential_id.as_ref() else {
        return Ok(String::new());
    };
    let vault = {
        let guard = state.vault_read()?;
        guard
            .as_ref()
            .ok_or_else(|| AppError::Auth("保险库未解锁".into()))?
            .clone()
    };
    let conn = state.conn()?;
    fetch_file_password(&conn, cred_id, &vault)
}

/// 连接到一个文件账号，返回 `backendId`（前端后续文件操作用它引用）。
///
/// 幂等：同一 account_id 重复 connect 返回同一 backendId，避免连接泄漏。
#[tauri::command]
pub async fn file_connect(account_id: String, state: State<'_, AppState>) -> AppResult<String> {
    // 幂等：已存在连接直接返回。
    if let Some((backend_id, _)) = state.file_backends.lock().get(&account_id).cloned() {
        return Ok(backend_id);
    }

    let account = {
        let conn = state.conn()?;
        get_file_account(&conn, &account_id)?
            .ok_or_else(|| AppError::NotFound(format!("文件账号 {} 不存在", account_id)))?
    };

    let backend = tokio::time::timeout(CONNECT_TIMEOUT, create_backend(state.inner(), &account))
        .await
        .map_err(|_| {
            AppError::Storage(format!(
                "连接文件账号 `{}` 超时（{} 秒）",
                account.name,
                CONNECT_TIMEOUT.as_secs()
            ))
        })??;

    let backend_id = uuid::Uuid::new_v4().to_string();
    state
        .file_backends
        .lock()
        .insert(account_id, (backend_id.clone(), backend));
    Ok(backend_id)
}

/// 获取已连接后端的初始浏览路径。
///
/// FTP 为登录后的 PWD（可能是家目录）；SMB/NFS 为账号配置的起始子目录；
/// S3 等无目录概念的实现返回 `""`。
#[tauri::command]
pub async fn file_pwd(backend_id: String, state: State<'_, AppState>) -> AppResult<String> {
    let backend = get_backend(&state, &backend_id)?;
    backend.root_path().await
}

/// 断开一个文件后端连接（按 backendId 查找对应 account_id 移除）。
///
/// 移除后执行协议级优雅关闭（FTP QUIT / SMB TREE_DISCONNECT / NFS UMOUNT），
/// 并加超时：关闭失败不阻止前端完成断开。
#[tauri::command]
pub async fn file_disconnect(backend_id: String, state: State<'_, AppState>) -> AppResult<()> {
    let backend = {
        let mut map = state.file_backends.lock();
        let account_id = map
            .iter()
            .find(|(_, (bid, _))| bid == &backend_id)
            .map(|(aid, _)| aid.clone());
        match account_id {
            Some(aid) => map.remove(&aid).map(|(_, backend)| backend),
            None => None,
        }
    };
    match backend {
        Some(backend) => {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, backend.close()).await;
            Ok(())
        }
        None => Err(AppError::NotFound(format!(
            "文件后端连接 {} 不存在",
            backend_id
        ))),
    }
}

// ---------------------------------------------------------------------------
// 文件操作（按 backendId 从运行时 map 取后端）
// ---------------------------------------------------------------------------

/// 从运行时 map 取出后端句柄（按 backendId 反查）；不存在返回错误。
fn get_backend(state: &AppState, backend_id: &str) -> AppResult<Arc<dyn FileBackend>> {
    state
        .file_backends
        .lock()
        .iter()
        .find(|(_, (bid, _))| bid == backend_id)
        .map(|(_, (_, b))| b.clone())
        .ok_or_else(|| AppError::NotFound(format!("文件后端连接 {} 不存在", backend_id)))
}

/// 列出远程目录内容。
#[tauri::command]
pub async fn file_list(
    backend_id: String,
    path: String,
    state: State<'_, AppState>,
) -> AppResult<Vec<FileEntry>> {
    let backend = get_backend(&state, &backend_id)?;
    backend.list_dir(&path).await
}

/// 获取远程文件元信息。
#[tauri::command]
pub async fn file_stat(
    backend_id: String,
    path: String,
    state: State<'_, AppState>,
) -> AppResult<FileMeta> {
    let backend = get_backend(&state, &backend_id)?;
    backend.stat(&path).await
}

/// 创建远程目录。
#[tauri::command]
pub async fn file_mkdir(
    backend_id: String,
    path: String,
    state: State<'_, AppState>,
) -> AppResult<()> {
    let backend = get_backend(&state, &backend_id)?;
    backend.mkdir(&path).await
}

/// 重命名远程文件/目录。
#[tauri::command]
pub async fn file_rename(
    backend_id: String,
    oldpath: String,
    newpath: String,
    state: State<'_, AppState>,
) -> AppResult<()> {
    let backend = get_backend(&state, &backend_id)?;
    backend.rename(&oldpath, &newpath).await
}

/// 删除远程文件或目录。
#[tauri::command]
pub async fn file_remove(
    backend_id: String,
    path: String,
    is_dir: bool,
    state: State<'_, AppState>,
) -> AppResult<()> {
    let backend = get_backend(&state, &backend_id)?;
    if is_dir {
        backend.remove_dir(&path).await
    } else {
        backend.remove_file(&path).await
    }
}

/// 下载任务参数。
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDownloadParams {
    pub backend_id: String,
    pub remote_path: String,
    pub local_path: String,
    pub task_id: String,
}

/// 下载远程文件到本地（异步任务，进度通过事件推送）。
#[tauri::command]
pub async fn file_download(
    params: FileDownloadParams,
    state: State<'_, AppState>,
    app: AppHandle,
) -> AppResult<()> {
    let backend = get_backend(&state, &params.backend_id)?;
    let local = PathBuf::from(&params.local_path);
    let task_id = params.task_id.clone();
    let app_for_progress = app.clone();

    let result = backend
        .download(&params.remote_path, &local, {
            let throttle = events::ProgressThrottle::new();
            Arc::new(move |transferred, total| {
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
        })
        .await;

    match result {
        Ok(()) => {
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
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileUploadParams {
    pub backend_id: String,
    pub local_path: String,
    pub remote_path: String,
    pub task_id: String,
}

/// 上传本地文件到远程（异步任务，进度通过事件推送）。
#[tauri::command]
pub async fn file_upload(
    params: FileUploadParams,
    state: State<'_, AppState>,
    app: AppHandle,
) -> AppResult<()> {
    let backend = get_backend(&state, &params.backend_id)?;
    let local = PathBuf::from(&params.local_path);
    let task_id = params.task_id.clone();
    let app_for_progress = app.clone();

    let result = backend
        .upload(&local, &params.remote_path, {
            let throttle = events::ProgressThrottle::new();
            Arc::new(move |transferred, total| {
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
        })
        .await;

    match result {
        Ok(()) => {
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
