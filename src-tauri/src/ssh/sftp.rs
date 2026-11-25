//! SFTP 子系统封装。
//!
//! [`SftpSession`] 持有一个 [`russh_sftp::client::SftpSession`]，对外提供
//! 目录列举、文件元信息、上传、下载、重命名、删除等高层操作。所有方法
//! 把 russh-sftp 的错误统一映射到 [`crate::error::AppError`]。
//!
//! 上传/下载采用分块循环 + 进度回调的形式，调用方（传输命令层）可在回调里
//! emit [`crate::events::TRANSFER_PROGRESS`] 等事件。
//!
//! 本类型同时实现 [`crate::file_backend::FileBackend`] trait，作为文件后端抽象
//! 的 SFTP 实现（S3 等其他协议见 [`crate::file_backend::s3`]）。

use std::path::Path;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use russh::client::Handle;
use russh_sftp::client::SftpSession as RawSftpSession;

use crate::error::{AppError, AppResult};
use crate::file_backend::{FileBackend, ProgressCb};
use crate::ssh::client::ClientHandler;

// ===========================================================================
// 数据模型（已迁移至 [`crate::file_backend`]，此处 re-export 以保持向后兼容）
// ===========================================================================

pub use crate::file_backend::{FileEntry, FileMeta};

// 取消标志与传输结果定义在 file_backend（五个后端共用），这里 re-export 以保持
// `crate::ssh::sftp::CancelFlag` 等既有路径可用。
pub use crate::file_backend::{CancelFlag, TransferOutcome, never_cancel};

use crate::file_backend::{
    ReadChunker, download_to_local, ensure_local_writable, upload_from_local,
};

/// SFTP 客户端侧的文件元信息类型别名（russh-sftp 把它定义为
/// `protocol::FileAttributes` 的别名）。
type SftpMetadata = russh_sftp::client::fs::Metadata;

// ===========================================================================
// SftpSession 包装
// ===========================================================================

/// 对 [`russh_sftp::client::SftpSession`] 的薄封装。
pub struct SftpSession {
    /// 底层 russh-sftp 会话。
    pub channel: RawSftpSession,
}

/// 在已有 SSH 连接上打开 SFTP 子系统。
///
/// 步骤：`channel_open_session` → `request_subsystem("sftp")` →
/// `SftpSession::new(channel.into_stream())`。
pub async fn open_sftp(handle: &Handle<ClientHandler>) -> AppResult<SftpSession> {
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|e| AppError::Ssh(format!("打开 SFTP channel 失败: {}", e)))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| AppError::Ssh(format!("请求 sftp 子系统失败: {}", e)))?;
    let sftp = RawSftpSession::new(channel.into_stream())
        .await
        .map_err(|e| AppError::Ssh(format!("初始化 SFTP 会话失败: {}", e)))?;
    Ok(SftpSession { channel: sftp })
}

impl SftpSession {
    /// 列举目录下的所有条目（自动跳过 `.` 和 `..`，由 russh-sftp 处理）。
    pub async fn list_dir(&self, path: &str) -> AppResult<Vec<FileEntry>> {
        let mut out = Vec::new();
        // read_dir 返回 ReadDir 迭代器；逐项转换。
        let iter = self
            .channel
            .read_dir(path)
            .await
            .map_err(|e| AppError::Ssh(format!("read_dir `{}` 失败: {}", path, e)))?;
        for entry in iter {
            let name = entry.file_name();
            let meta = entry.metadata();
            out.push(FileEntry {
                name,
                is_dir: meta.is_dir(),
                size: meta.len(),
                modified: format_modified(&meta),
            });
        }
        Ok(out)
    }

    /// 获取单个路径的元信息。
    pub async fn stat(&self, path: &str) -> AppResult<FileMeta> {
        let meta = self
            .channel
            .metadata(path)
            .await
            .map_err(|e| AppError::Ssh(format!("stat `{}` 失败: {}", path, e)))?;
        Ok(FileMeta {
            size: meta.len(),
            is_dir: meta.is_dir(),
            modified: format_modified(&meta),
        })
    }

    /// 获取远程当前工作目录（绝对路径）。
    ///
    /// SFTP 会话初始 cwd 是登录用户家目录，但该路径可能是相对的（"."）。
    /// 通过 SSH_FXP_REALPATH 解析成绝对路径，供前端在连接后统一用绝对路径
    /// 导航（面包屑 / 上级目录计算依赖绝对路径）。
    pub async fn cwd(&self) -> AppResult<String> {
        self.channel
            .canonicalize(".")
            .await
            .map_err(|e| AppError::Ssh(format!("解析当前目录失败: {}", e)))
    }

    /// 读取远程文件的开头部分（只读预览用，不落盘）。
    ///
    /// 最多读 `max_bytes` 字节，返回 `(读到的字节, 文件总大小, 是否未读完)`。
    /// 文件以只读方式打开，远端不受影响。总大小取自元信息；元信息偏小
    /// （读到的比它多）时以实际读到的为准，此时不算截断。
    pub async fn read_prefix(
        &self,
        path: &str,
        max_bytes: usize,
    ) -> AppResult<(Vec<u8>, u64, bool)> {
        let total = self
            .channel
            .metadata(path)
            .await
            .map_err(|e| AppError::Ssh(format!("stat `{}` 失败: {}", path, e)))?
            .len();
        let mut file = self
            .channel
            .open(path)
            .await
            .map_err(|e| AppError::Ssh(format!("打开远程文件 `{}` 失败: {}", path, e)))?;
        let mut out: Vec<u8> = Vec::with_capacity(max_bytes.min(256 * 1024));
        let mut buf = vec![0u8; 32 * 1024];
        use tokio::io::AsyncReadExt;
        while out.len() < max_bytes {
            let want = (max_bytes - out.len()).min(buf.len());
            let n = file
                .read(&mut buf[..want])
                .await
                .map_err(|e| AppError::Ssh(format!("读取远程文件 `{}` 失败: {}", path, e)))?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        let read = out.len() as u64;
        let size = total.max(read);
        Ok((out, size, read < size))
    }

    /// 下载远程文件到本地路径，逐块写盘并回调进度。
    ///
    /// `progress(transferred, total)`：`total` 来自远程文件元信息；若获取失败
    /// 则传 0，调用方可据此判断能否显示百分比。
    ///
    /// 目标文件在传输期间原封不动，成功后才改名到位；取消或出错时目标保持原样
    /// （落盘逻辑见 [`download_to_local`]，历史缺陷 11-10 #23：以前一上来就
    /// `File::create` 截断目标，失败会留下半截文件，覆盖场景下原来那份也已被销毁）。
    pub async fn download(
        &self,
        remote: &str,
        local_path: &Path,
        progress: ProgressCb,
        cancel: CancelFlag,
    ) -> AppResult<TransferOutcome> {
        // 取文件大小用于进度百分比（失败则置 0）。
        let total = self
            .channel
            .metadata(remote)
            .await
            .map(|m| m.len())
            .unwrap_or(0);

        // 目标已存在时先确认能写：被占用/无权限在下载开始前就报错。
        ensure_local_writable(local_path).await?;

        let remote_file = self
            .channel
            .open(remote)
            .await
            .map_err(|e| AppError::Ssh(format!("打开远程文件 `{}` 失败: {}", remote, e)))?;
        let mut source = ReadChunker::new(remote_file, |e| {
            AppError::Ssh(format!("读取远程文件失败: {}", e))
        });
        download_to_local(local_path, total, &progress, &cancel, &mut source).await
    }

    /// 上传本地文件到远程路径，逐块上传并回调进度。
    ///
    /// `progress(transferred, total)`：`total` 来自本地文件元信息。
    ///
    /// 远端目标在传输期间原封不动：数据先写到 `<remote>.xterm-part`，全部写完后
    /// 改名到位；`cancel` 置位或出错时删掉临时文件，返回 [`TransferOutcome::Cancelled`]
    /// 或错误（历史缺陷 11-10 #23：以前直接截断远端目标再写）。
    pub async fn upload(
        &self,
        local_path: &Path,
        remote: &str,
        progress: ProgressCb,
        cancel: CancelFlag,
    ) -> AppResult<TransferOutcome> {
        let local_meta = tokio::fs::metadata(local_path).await.map_err(|e| {
            AppError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "无法读取文件信息 `{}`: {}（请检查文件是否存在、是否被其他程序占用）",
                    local_path.display(),
                    e
                ),
            ))
        })?;
        let total = local_meta.len();

        let local_file = tokio::fs::File::open(local_path).await.map_err(|e| {
            AppError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "无法打开本地文件 `{}`: {}（请检查文件是否被其他程序占用或权限不足）",
                    local_path.display(),
                    e
                ),
            ))
        })?;

        // 目标原本是否存在：决定改名被服务端以「目标已存在」拒绝时，能否删掉旧目标重试。
        let target_existed = self.channel.metadata(remote).await.is_ok();
        let part_remote = format!("{remote}{}", crate::file_backend::PART_SUFFIX);
        let part_remote_to_discard = part_remote.clone();
        let remote_file = self
            .channel
            .create(&part_remote)
            .await
            .map_err(|e| AppError::Ssh(format!("创建远程临时文件 `{}` 失败: {}", part_remote, e)))?;

        upload_from_local(
            local_file,
            remote_file,
            total,
            &progress,
            &cancel,
            move || async move {
                self.rename_upload_into_place(&part_remote, remote, target_existed)
                    .await
            },
            move || async move {
                let _ = self.channel.remove_file(&part_remote_to_discard).await;
            },
        )
        .await
    }

    /// 把上传完的临时文件改名到目标路径。
    ///
    /// 多数 SFTP 服务端（OpenSSH 等）的 rename 与 POSIX 语义一致，直接替换已存在
    /// 的目标。少数实现按规范在目标已存在时返回 `Failure`；目标原本就存在时走下面的
    /// **非破坏性**顺序：旧目标先挪到备份名 → 新文件改名到位 → 删备份。任何一步
    /// 失败都把备份挪回原名，用户原来的文件不会丢。其它错误原样返回，不动旧目标。
    ///
    /// `Failure` 是笼统的状态码，第一次改名失败未必真的是「目标已存在」，所以不能
    /// 先删旧目标再改名。
    async fn rename_upload_into_place(
        &self,
        from: &str,
        to: &str,
        target_existed: bool,
    ) -> AppResult<()> {
        let err = match self.rename_raw(from, to).await {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        let refused_because_target_exists = matches!(
            &err,
            russh_sftp::client::error::Error::Status(status)
                if status.status_code == russh_sftp::protocol::StatusCode::Failure
        );
        if !(target_existed && refused_because_target_exists) {
            return Err(AppError::Ssh(format!(
                "rename `{}` -> `{}` 失败: {}",
                from, to, err
            )));
        }
        let backup = format!("{to}{}.old", crate::file_backend::PART_SUFFIX);
        self.channel
            .rename(to, &backup)
            .await
            .map_err(|e| AppError::Ssh(format!("rename `{}` -> `{}` 失败: {}", to, backup, e)))?;
        if let Err(e) = self.rename_raw(from, to).await {
            // 新文件没能就位：把旧目标挪回原名，不让用户原来的文件丢掉。
            if let Err(restore_err) = self.rename_raw(&backup, to).await {
                return Err(AppError::Ssh(format!(
                    "上传 `{}` 失败: {}；且原文件未能恢复（旧内容仍在 `{}`）: {}",
                    to, e, backup, restore_err
                )));
            }
            return Err(AppError::Ssh(format!(
                "rename `{}` -> `{}` 失败: {}",
                from, to, e
            )));
        }
        // 备份删不掉只留一个残件，不影响结果。
        let _ = self.channel.remove_file(&backup).await;
        Ok(())
    }

    /// 一次远端改名，保留协议层的原始错误（调用方据此区分状态码）。
    async fn rename_raw(&self, old: &str, new: &str) -> Result<(), russh_sftp::client::error::Error> {
        self.channel.rename(old, new).await
    }

    /// 重命名远程文件或目录。
    pub async fn rename(&self, oldpath: &str, newpath: &str) -> AppResult<()> {
        self.channel.rename(oldpath, newpath).await.map_err(|e| {
            AppError::Ssh(format!("rename `{}` -> `{}` 失败: {}", oldpath, newpath, e))
        })
    }

    /// 创建远程目录。
    pub async fn mkdir(&self, path: &str) -> AppResult<()> {
        self.channel
            .create_dir(path)
            .await
            .map_err(|e| AppError::Ssh(format!("mkdir `{}` 失败: {}", path, e)))
    }

    /// 删除远程文件。
    pub async fn remove_file(&self, path: &str) -> AppResult<()> {
        self.channel
            .remove_file(path)
            .await
            .map_err(|e| AppError::Ssh(format!("remove_file `{}` 失败: {}", path, e)))
    }

    /// 删除远程空目录。
    pub async fn remove_dir(&self, path: &str) -> AppResult<()> {
        self.channel
            .remove_dir(path)
            .await
            .map_err(|e| AppError::Ssh(format!("remove_dir `{}` 失败: {}", path, e)))
    }
}

// ===========================================================================
// FileBackend trait 实现（让 SftpSession 可作为通用文件后端使用）
// ===========================================================================

#[async_trait]
impl FileBackend for SftpSession {
    async fn list_dir(&self, path: &str) -> AppResult<Vec<FileEntry>> {
        SftpSession::list_dir(self, path).await
    }

    async fn stat(&self, path: &str) -> AppResult<FileMeta> {
        SftpSession::stat(self, path).await
    }

    async fn download(
        &self,
        remote: &str,
        local_path: &Path,
        progress: ProgressCb,
    ) -> AppResult<()> {
        SftpSession::download(self, remote, local_path, progress, never_cancel())
            .await
            .map(|_| ())
    }

    async fn upload(&self, local_path: &Path, remote: &str, progress: ProgressCb) -> AppResult<()> {
        SftpSession::upload(self, local_path, remote, progress, never_cancel())
            .await
            .map(|_| ())
    }

    async fn rename(&self, oldpath: &str, newpath: &str) -> AppResult<()> {
        SftpSession::rename(self, oldpath, newpath).await
    }

    async fn mkdir(&self, path: &str) -> AppResult<()> {
        SftpSession::mkdir(self, path).await
    }

    async fn remove_file(&self, path: &str) -> AppResult<()> {
        SftpSession::remove_file(self, path).await
    }

    async fn remove_dir(&self, path: &str) -> AppResult<()> {
        SftpSession::remove_dir(self, path).await
    }
}

/// 把 SFTP 元信息的 `modified()`（`SystemTime`）格式化为 RFC3339 字符串；
/// 失败返回 `None`。
fn format_modified(meta: &SftpMetadata) -> Option<String> {
    use std::time::SystemTime;
    let modified: SystemTime = meta.modified().ok()?;
    let dt: DateTime<Utc> = DateTime::<Utc>::from(modified);
    Some(dt.to_rfc3339())
}
