//! 文件后端抽象。
//!
//! 把"远程文件系统"这一概念从具体协议中解耦出来，定义统一的
//! [`FileBackend`] trait。当前实现：
//! - SFTP（[`crate::ssh::sftp::SftpSession`]）
//! - S3 及兼容存储（[`s3::S3Backend`]）
//! - FTP / FTPS（[`ftp::FtpBackend`]）
//! - SMB2/3（[`smb::SmbBackend`]）
//! - NFSv3/4.x（[`nfs::NfsBackend`]）
//!
//! 前端 `sftp_*` / `file_*` 命令、传输进度事件、`FileEntry`/`FileMeta` 数据结构
//! 保持协议无关，新协议只需实现本 trait 即可被现有 UI 与命令层复用。

pub mod ftp;
pub mod nfs;
pub mod s3;
pub mod smb;

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;

use crate::error::{AppError, AppResult};

// ===========================================================================
// 数据模型（serde 友好，直接序列化给前端）
// ===========================================================================

/// 目录项的精简信息（serde 友好，直接序列化给前端）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<String>,
}

/// 文件元信息。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileMeta {
    pub size: u64,
    pub is_dir: bool,
    pub modified: Option<String>,
}

/// 进度回调类型：`Arc<dyn Fn(transferred, total) + Send + Sync>`。
///
/// trait 对象方法不能使用泛型参数，故用 boxed 闭包。`Arc` 包装便于在 spawn 的
/// 异步任务之间克隆传递。`total` 未知时传 0，调用方可据此判断能否显示百分比。
pub type ProgressCb = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// 传输取消标志：置位后传输循环在下一个块边界（≤ 一块）退出。
pub type CancelFlag = std::sync::Arc<std::sync::atomic::AtomicBool>;

/// 不可取消的传输用的空标志（FileBackend trait 路径 / 内部调用）。
pub fn never_cancel() -> CancelFlag {
    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))
}

/// 传输结果：正常完成 / 被用户取消。
///
/// 取消不是错误：半截文件已清理（下载删本地临时文件、上传删远端临时文件），
/// 命令层不应 emit transfer:error（前端取消时已本地置 cancelled）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferOutcome {
    Completed,
    Cancelled,
}

/// 文件后端种类。
///
/// 用于运行时 map 区分不同后端实例（虽然 trait 对象本身已自描述，但前端 / 持久化
/// 需要一个稳定的字符串标识）。序列化为小写 "sftp" / "s3" / "ftp" / "ftps" /
/// "smb" / "nfs"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    Sftp,
    S3,
    Ftp,
    Ftps,
    Smb,
    Nfs,
}

impl BackendKind {
    /// 解析字符串为 BackendKind；非法输入回退到 Sftp。
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "s3" => BackendKind::S3,
            "ftp" => BackendKind::Ftp,
            "ftps" => BackendKind::Ftps,
            "smb" => BackendKind::Smb,
            "nfs" => BackendKind::Nfs,
            _ => BackendKind::Sftp,
        }
    }

    /// 中文展示名。
    pub fn label(self) -> &'static str {
        match self {
            BackendKind::Sftp => "SFTP",
            BackendKind::S3 => "S3",
            BackendKind::Ftp => "FTP",
            BackendKind::Ftps => "FTPS",
            BackendKind::Smb => "SMB",
            BackendKind::Nfs => "NFS",
        }
    }
}

// ===========================================================================
// 路径 / 时间辅助（各协议实现共用）
// ===========================================================================

/// `SystemTime` → RFC3339 字符串（本地进程时区无关，统一 UTC）；失败返回 `None`。
pub(crate) fn format_modified(t: std::time::SystemTime) -> Option<String> {
    let dt: chrono::DateTime<chrono::Utc> = t.into();
    Some(dt.to_rfc3339())
}

/// 规范化相对路径：去掉首尾 `/`，根为 `""`。
///
/// SMB / NFS / S3 的浏览路径都是"容器内相对路径"（共享根 / 导出根 / bucket 根）。
/// 注意：不替换反斜杠——NFS 允许文件名里出现 `\`，替换会把合法文件名改坏。
pub(crate) fn normalize_relative(path: &str) -> String {
    path.trim_matches('/').to_string()
}

/// 规范化用户输入的相对路径（账号表单 / 路径框）：把 Windows 风格 `\` 视为分隔符。
pub(crate) fn normalize_input_relative(path: &str) -> String {
    normalize_relative(&path.replace('\\', "/"))
}

/// 相对路径拼接；`base` 为空表示根。
pub(crate) fn join_relative(base: &str, name: &str) -> String {
    let base = normalize_relative(base);
    let name = normalize_relative(name);
    if base.is_empty() {
        name
    } else if name.is_empty() {
        base
    } else {
        format!("{}/{}", base, name)
    }
}

/// 绝对路径拼接（FTP / SFTP 语义，用 `/` 分隔）。
pub(crate) fn join_absolute(base: &str, name: &str) -> String {
    if base.is_empty() {
        return name.to_string();
    }
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        name.trim_start_matches('/')
    )
}

/// 是否是容器根（相对根 `""` 或绝对根 `"/"`）。
pub(crate) fn is_root_path(path: &str) -> bool {
    let p = path.trim();
    p.is_empty() || p == "/"
}

// ===========================================================================
// FileBackend trait
// ===========================================================================

/// 远程文件后端的统一抽象。
///
/// 所有方法异步，返回 [`AppResult`]。实现方负责把协议原生错误映射到
/// [`crate::error::AppError`] 的合适变体（SFTP 用 `Ssh`，S3 用 `Storage`）。
///
/// 方法语义参照 SFTP：路径用 `/` 分隔（S3 key 同样以 `/` 作为逻辑前缀分隔），
/// `mkdir` 在无目录概念的存储（如 S3）上可以是空操作或写入占位对象。
#[async_trait]
pub trait FileBackend: Send + Sync {
    /// 列举目录下的所有条目（实现方自行决定是否跳过 `.` / `..`）。
    async fn list_dir(&self, path: &str) -> AppResult<Vec<FileEntry>>;

    /// 获取单个路径的元信息。
    async fn stat(&self, path: &str) -> AppResult<FileMeta>;

    /// 下载远程文件到本地路径，逐块写盘并通过 `progress` 回调进度。
    async fn download(
        &self,
        remote: &str,
        local_path: &Path,
        progress: ProgressCb,
    ) -> AppResult<()>;

    /// 上传本地文件到远程路径，逐块上传并通过 `progress` 回调进度。
    ///
    /// 目标在传输期间原封不动：各后端先写 [`PART_SUFFIX`] 临时文件，全部写完后才
    /// 改名到位；取消或出错只清理临时文件（与 [`download_to_temp`] 对称）。
    async fn upload(&self, local_path: &Path, remote: &str, progress: ProgressCb) -> AppResult<()>;

    /// 重命名远程文件或目录。
    async fn rename(&self, oldpath: &str, newpath: &str) -> AppResult<()>;

    /// 创建远程目录。
    async fn mkdir(&self, path: &str) -> AppResult<()>;

    /// 删除远程文件。
    async fn remove_file(&self, path: &str) -> AppResult<()>;

    /// 删除远程空目录（或递归删除，由实现决定）。
    async fn remove_dir(&self, path: &str) -> AppResult<()>;

    /// 连接成功后的初始浏览路径。
    ///
    /// FTP 返回登录后的 PWD（可能是家目录而非 `/`）；SMB / NFS 返回账号配置的
    /// `base_path`（共享/导出内相对路径）；S3 等无目录概念的实现返回 `""`。
    /// 前端用 `file_pwd` 命令读取，据此决定首次列目录的路径。
    async fn root_path(&self) -> AppResult<String> {
        Ok(String::new())
    }

    /// 优雅关闭连接（断开时调用）。默认 no-op。
    ///
    /// FTP 发送 QUIT、SMB 断开共享、NFS 执行 UMOUNT；无长连接的 S3 无需实现。
    /// 命令层会加超时并忽略关闭错误——关闭失败不应阻止前端完成断开。
    async fn close(&self) -> AppResult<()> {
        Ok(())
    }
}

// ===========================================================================
// 传输落盘（各后端共用）
// ===========================================================================

/// 传输中途使用的临时文件后缀：目标文件在传输期间原封不动，成功后才改名到位。
pub(crate) const PART_SUFFIX: &str = ".xterm-part";

/// 默认的读写块大小（64 KiB），兼顾吞吐与进度刷新频率。
const CHUNK_SIZE: usize = 64 * 1024;

/// `path` 旁边的临时文件路径（`a.txt` → `a.txt.xterm-part`）。
pub(crate) fn part_path_of(path: &Path) -> std::path::PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    path.with_file_name(format!("{name}{PART_SUFFIX}"))
}

/// 分块数据源：各后端把自己的读取方式适配到这一个方法上（NFS / SMB 是主动拉取，
/// SFTP / FTP / S3 是现成的流）。实现方负责把协议错误映射成合适的 [`AppError`]。
#[async_trait]
pub trait ChunkSource: Send {
    /// 读下一块；`None` 表示读完。
    async fn next_chunk(&mut self) -> AppResult<Option<Vec<u8>>>;
}

/// 把任何 [`AsyncRead`] 适配成 [`ChunkSource`]，每次读一块；读取错误经 `map_err`
/// 转成 [`AppError`]。
pub struct ReadChunker<R> {
    inner: R,
    buf: Vec<u8>,
    map_err: Arc<dyn Fn(std::io::Error) -> AppError + Send + Sync>,
}

impl<R: tokio::io::AsyncRead + Unpin + Send> ReadChunker<R> {
    pub fn new<F>(inner: R, map_err: F) -> Self
    where
        F: Fn(std::io::Error) -> AppError + Send + Sync + 'static,
    {
        Self {
            inner,
            buf: vec![0u8; CHUNK_SIZE],
            map_err: Arc::new(map_err),
        }
    }
}

#[async_trait]
impl<R: tokio::io::AsyncRead + Unpin + Send> ChunkSource for ReadChunker<R> {
    async fn next_chunk(&mut self) -> AppResult<Option<Vec<u8>>> {
        use tokio::io::AsyncReadExt;
        let n = self
            .inner
            .read(&mut self.buf)
            .await
            .map_err(|e| (self.map_err)(e))?;
        Ok(if n == 0 {
            None
        } else {
            Some(self.buf[..n].to_vec())
        })
    }
}

/// 覆盖已存在的本地文件前先确认它能被写入：被其他程序占用、无权限时在传输
/// **开始前**就报错，而不是传完才发现没法就位。只打开不写，不改动内容与时间。
pub(crate) async fn ensure_local_writable(local_path: &Path) -> AppResult<()> {
    if !local_path.exists() {
        return Ok(());
    }
    tokio::fs::OpenOptions::new()
        .write(true)
        .open(local_path)
        .await
        .map(|_| ())
        .map_err(|e| {
            crate::error::AppError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "无法覆盖本地文件 `{}`: {}（可能被其他程序占用或没有写入权限）",
                    local_path.display(),
                    e
                ),
            ))
        })
}

/// [`download_to_temp`] 的结果：临时文件已写好但尚未就位，或者被取消。
pub(crate) enum Downloaded {
    Staged(StagedDownload),
    Cancelled,
}

/// 已写好、尚未就位的下载：数据在目标旁的临时文件里，目标本身原封不动。
/// 没有调用 [`Self::commit`] 就丢弃时，临时文件会被清掉。
pub(crate) struct StagedDownload {
    part_path: std::path::PathBuf,
    target: std::path::PathBuf,
}

impl StagedDownload {
    /// 在目标旁新建临时文件，返回它的写句柄。
    ///
    /// 数据由调用方自己往句柄里写（如堡垒机下载的分块写入）；
    /// [`download_to_temp`] 内部也用它。
    pub(crate) async fn create(target: &Path) -> AppResult<(tokio::fs::File, Self)> {
        let part_path = part_path_of(target);
        let file = tokio::fs::File::create(&part_path).await.map_err(|e| {
            AppError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "无法创建临时文件 `{}`: {}（请检查目标目录是否有写入权限）",
                    part_path.display(),
                    e
                ),
            ))
        })?;
        Ok((
            file,
            StagedDownload {
                part_path,
                target: target.to_path_buf(),
            },
        ))
    }

    /// 把临时文件改名到目标。失败则删掉临时文件并报错（Windows 上常见原因是
    /// 目标被其他程序占用）。
    pub(crate) async fn commit(self) -> AppResult<()> {
        if let Err(e) = tokio::fs::rename(&self.part_path, &self.target).await {
            let _ = tokio::fs::remove_file(&self.part_path).await;
            return Err(AppError::Io(std::io::Error::new(
                e.kind(),
                format!(
                    "无法把下载的文件放到 `{}`: {}（目标可能被其他程序占用）",
                    self.target.display(),
                    e
                ),
            )));
        }
        Ok(())
    }
}

impl Drop for StagedDownload {
    fn drop(&mut self) {
        // 已提交时临时文件已不存在，这里的删除自然落空。
        let _ = std::fs::remove_file(&self.part_path);
    }
}

/// 下载的落盘部分，所有后端共用：写到 [`PART_SUFFIX`] 临时文件，再由调用方
/// [`StagedDownload::commit`] 改名到位。协议上还有收尾步骤的（如 FTP 读完数据后
/// 要 `finish()`）放在这两步之间。没有收尾步骤的直接用 [`download_to_local`]。
///
/// 历史缺陷（11-10 #23）：各后端都先 `File::create` 截断目标再写，传输出错就留下
/// 半截文件；覆盖场景下原来那份完整文件更是已经被销毁（FTP / SMB / NFS 还会把
/// 目标路径整个删掉）。现在传输期间目标原封不动，取消或出错只清理临时文件。
pub(crate) async fn download_to_temp(
    local_path: &Path,
    total: u64,
    progress: &ProgressCb,
    cancel: &CancelFlag,
    source: &mut dyn ChunkSource,
) -> AppResult<Downloaded> {
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncWriteExt;

    let (mut file, staged) = StagedDownload::create(local_path).await?;

    let written: AppResult<bool> = async {
        let mut transferred: u64 = 0;
        loop {
            // 先看取消再读：读完最后一块之后才置位的取消也要被看见。
            if cancel.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let Some(chunk) = source.next_chunk().await? else {
                break;
            };
            file.write_all(&chunk).await.map_err(|e| {
                AppError::Io(std::io::Error::new(
                    e.kind(),
                    format!("写入本地文件失败: {}", e),
                ))
            })?;
            transferred += chunk.len() as u64;
            progress(transferred, total);
        }
        file.flush().await.map_err(|e| {
            AppError::Io(std::io::Error::new(
                e.kind(),
                format!("刷新本地文件失败: {}", e),
            ))
        })?;
        Ok(true)
    }
    .await;
    drop(file);

    match written {
        Ok(true) => Ok(Downloaded::Staged(staged)),
        // 取消或出错：`staged` 在这里被丢弃，临时文件随之删除，目标保持原样。
        Err(e) => Err(e),
        _ => Ok(Downloaded::Cancelled),
    }
}

/// [`download_to_temp`] + [`StagedDownload::commit`]：没有协议收尾步骤时的快捷方式。
pub(crate) async fn download_to_local(
    local_path: &Path,
    total: u64,
    progress: &ProgressCb,
    cancel: &CancelFlag,
    source: &mut dyn ChunkSource,
) -> AppResult<TransferOutcome> {
    match download_to_temp(local_path, total, progress, cancel, source).await? {
        Downloaded::Staged(staged) => staged.commit().await.map(|_| TransferOutcome::Completed),
        Downloaded::Cancelled => Ok(TransferOutcome::Cancelled),
    }
}

/// 上传的发送部分：读 `local` 写进**已经打开的远程临时文件** `remote_tmp`。
///
/// 与 [`download_to_local`] 对称：全部写完后调用 `commit` 把临时文件改名到位；
/// 取消或出错时调用 `discard` 删掉临时文件。远端目标在整个过程中原封不动。
/// 写完先关闭远程句柄（SFTP 的 CLOSE 让服务端落盘），再决定提交还是丢弃。
pub(crate) async fn upload_from_local<L, W, C, CF, D, DF>(
    mut local: L,
    mut remote_tmp: W,
    total: u64,
    progress: &ProgressCb,
    cancel: &CancelFlag,
    commit: C,
    discard: D,
) -> AppResult<TransferOutcome>
where
    L: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
    C: FnOnce() -> CF,
    CF: std::future::Future<Output = AppResult<()>>,
    D: FnOnce() -> DF,
    DF: std::future::Future<Output = ()>,
{
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let sent = async {
        let mut transferred: u64 = 0;
        let mut buf = vec![0u8; CHUNK_SIZE];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let n = local
                .read(&mut buf)
                .await
                .map_err(|e| crate::error::AppError::Ssh(format!("读取本地文件失败: {}", e)))?;
            if n == 0 {
                break;
            }
            remote_tmp
                .write_all(&buf[..n])
                .await
                .map_err(|e| crate::error::AppError::Ssh(format!("写入远程文件失败: {}", e)))?;
            transferred += n as u64;
            progress(transferred, total);
        }
        remote_tmp
            .flush()
            .await
            .map_err(|e| crate::error::AppError::Ssh(format!("flush 远程文件失败: {}", e)))?;
        Ok(true)
    };
    let sent = sent.await;
    // 关闭句柄，确保服务端落盘；关闭失败不改变结果（后续 rename / remove 会报错）。
    let _ = remote_tmp.shutdown().await;
    drop(remote_tmp);

    match sent {
        Ok(true) => match commit().await {
            Ok(()) => Ok(TransferOutcome::Completed),
            Err(e) => {
                discard().await;
                Err(e)
            }
        },
        outcome => {
            discard().await;
            match outcome {
                Err(e) => Err(e),
                _ => Ok(TransferOutcome::Cancelled),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    use super::*;

    /// 独立的临时目录，测试结束尽力删除。
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let dir = std::env::temp_dir().join(format!(
                "xterm-transfer-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    fn noop_progress() -> ProgressCb {
        Arc::new(|_, _| {})
    }

    /// 给出 `data` 的前 `limit` 字节后报错的读取端（模拟连接中途断开）。
    struct FlakyReader {
        data: &'static [u8],
        pos: usize,
        limit: usize,
    }

    impl AsyncRead for FlakyReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let this = &mut *self;
            let end = (this.pos + buf.remaining()).min(this.limit).min(this.data.len());
            let n = end - this.pos;
            buf.put_slice(&this.data[this.pos..end]);
            this.pos = end;
            if n == 0 && this.pos < this.data.len() {
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "connection reset",
                )));
            }
            Poll::Ready(Ok(()))
        }
    }

    /// 收下 `limit` 字节后报错的写入端。
    struct FlakyWriter {
        limit: usize,
        accepted: usize,
    }

    impl AsyncWrite for FlakyWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let this = &mut *self;
            let room = this.limit - this.accepted;
            if room == 0 {
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "connection reset",
                )));
            }
            let n = room.min(buf.len());
            this.accepted += n;
            Poll::Ready(Ok(n))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// 只返回 `chunks` 里剩余内容的数据源。
    struct FixedSource {
        chunks: std::collections::VecDeque<Vec<u8>>,
    }

    #[async_trait]
    impl ChunkSource for FixedSource {
        async fn next_chunk(&mut self) -> AppResult<Option<Vec<u8>>> {
            Ok(self.chunks.pop_front())
        }
    }

    /// #23：下载成功后才替换目标，目录里不留临时文件。
    #[tokio::test]
    async fn download_replaces_target_only_after_success() {
        let dir = TempDir::new("dl-ok");
        let target = dir.path("a.txt");
        std::fs::write(&target, "old content").unwrap();

        let mut source = FixedSource {
            chunks: ["hello ".into(), "world".into()].into(),
        };
        let out = download_to_local(&target, 11, &noop_progress(), &never_cancel(), &mut source)
            .await
            .unwrap();

        assert_eq!(out, TransferOutcome::Completed);
        assert_eq!(read(&target), "hello world");
        assert_eq!(dir.names(), ["a.txt"]);
    }

    /// #23：下载中途出错，原来那份完整的目标文件必须原样保留（以前它已经被截断）。
    #[tokio::test]
    async fn download_error_keeps_existing_target() {
        let dir = TempDir::new("dl-err");
        let target = dir.path("a.txt");
        std::fs::write(&target, "old content").unwrap();

        let mut source = ReadChunker::new(
            FlakyReader {
                data: b"hello world",
                pos: 0,
                limit: 5,
            },
            crate::error::AppError::Io,
        );
        let err = download_to_local(&target, 11, &noop_progress(), &never_cancel(), &mut source)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("connection reset"), "{err}");
        assert_eq!(read(&target), "old content");
        assert_eq!(dir.names(), ["a.txt"]);
    }

    /// #23：用户取消下载，临时文件清掉，目标不变。
    #[tokio::test]
    async fn download_cancel_keeps_target_and_removes_temp() {
        let dir = TempDir::new("dl-cancel");
        let target = dir.path("a.txt");
        std::fs::write(&target, "old content").unwrap();

        let cancel = CancelFlag::default();
        let mut source = FixedSource {
            chunks: vec![b"partial".to_vec()].into(),
        };
        let progress: ProgressCb = Arc::new({
            let cancel = cancel.clone();
            move |_, _| cancel.store(true, Ordering::Relaxed)
        });
        let out = download_to_local(&target, 99, &progress, &cancel, &mut source)
            .await
            .unwrap();

        assert_eq!(out, TransferOutcome::Cancelled);
        assert_eq!(read(&target), "old content");
        assert_eq!(dir.names(), ["a.txt"]);
    }

    /// #23：目标原本不存在时下载失败，不能留下任何文件。
    #[tokio::test]
    async fn download_error_leaves_nothing_behind_when_target_was_absent() {
        let dir = TempDir::new("dl-fresh");
        let target = dir.path("new.txt");

        let mut source = ReadChunker::new(
            FlakyReader {
                data: b"hello world",
                pos: 0,
                limit: 0,
            },
            crate::error::AppError::Io,
        );
        assert!(
            download_to_local(&target, 11, &noop_progress(), &never_cancel(), &mut source)
                .await
                .is_err()
        );

        assert_eq!(dir.names(), Vec::<String>::new());
    }

    /// #23：目标被别的程序占用、没法就位时，在传输开始前就报错。
    #[tokio::test]
    async fn ensure_local_writable_rejects_directory_target() {
        let dir = TempDir::new("writable");
        // 目标是个目录：不可能被文件覆盖。
        std::fs::create_dir(dir.path("sub")).unwrap();
        assert!(ensure_local_writable(&dir.path("sub")).await.is_err());
        // 不存在的目标和普通文件都放行。
        assert!(ensure_local_writable(&dir.path("missing.txt")).await.is_ok());
        std::fs::write(dir.path("plain.txt"), "x").unwrap();
        assert!(ensure_local_writable(&dir.path("plain.txt")).await.is_ok());
    }

    /// #23：上传全部写完才提交（改名到位），不调用丢弃。
    #[tokio::test]
    async fn upload_commits_only_after_everything_is_written() {
        let mut local = &b"file content"[..];
        // 读端要一直留着：duplex 的对端被丢掉后，写端一写就报错。
        let (_remote_reader, mut remote_tmp) = tokio::io::duplex(64);
        let (committed, discarded) = (AtomicBool::new(false), AtomicBool::new(false));

        let out = upload_from_local(
            &mut local,
            &mut remote_tmp,
            12,
            &noop_progress(),
            &never_cancel(),
            || async { committed.store(true, Ordering::SeqCst); Ok(()) },
            || async { discarded.store(true, Ordering::SeqCst) },
        )
        .await
        .unwrap();

        assert_eq!(out, TransferOutcome::Completed);
        assert!(committed.load(Ordering::SeqCst));
        assert!(!discarded.load(Ordering::SeqCst));
    }

    /// #23：上传中途连接断开，丢弃临时文件、不提交，远端原目标不受影响。
    #[tokio::test]
    async fn upload_error_discards_temp_without_committing() {
        let mut local = &b"file content, longer than the limit"[..];
        let mut remote_tmp = FlakyWriter { limit: 4, accepted: 0 };
        let commits = AtomicUsize::new(0);
        let discards = AtomicUsize::new(0);

        let err = upload_from_local(
            &mut local,
            &mut remote_tmp,
            40,
            &noop_progress(),
            &never_cancel(),
            || async { commits.fetch_add(1, Ordering::SeqCst); Ok(()) },
            || async { discards.fetch_add(1, Ordering::SeqCst); },
        )
        .await
        .unwrap_err();

        assert!(err.to_string().contains("connection reset"), "{err}");
        assert_eq!(commits.load(Ordering::SeqCst), 0);
        assert_eq!(discards.load(Ordering::SeqCst), 1);
    }

    /// #23：提交（改名）失败时同样丢弃临时文件。
    #[tokio::test]
    async fn upload_discards_temp_when_commit_fails() {
        let mut local = &b"abc"[..];
        let (_remote_reader, mut remote_tmp) = tokio::io::duplex(64);
        let discards = AtomicUsize::new(0);

        let err = upload_from_local(
            &mut local,
            &mut remote_tmp,
            3,
            &noop_progress(),
            &never_cancel(),
            || async { Err(crate::error::AppError::Ssh("rename failed".into())) },
            || async { discards.fetch_add(1, Ordering::SeqCst); },
        )
        .await
        .unwrap_err();

        assert!(err.to_string().contains("rename failed"));
        assert_eq!(discards.load(Ordering::SeqCst), 1);
    }

    /// 临时文件名：加在原名之后，不替换扩展名。
    #[test]
    fn part_path_appends_suffix_after_the_whole_name() {
        let p = Path::new("/tmp/dir/archive.tar.gz");
        assert_eq!(
            part_path_of(p),
            Path::new("/tmp/dir/archive.tar.gz.xterm-part")
        );
    }

    /// `ReadChunker` 按块吐出全部数据，最后返回 `None`。
    #[tokio::test]
    async fn read_chunker_yields_everything_then_none() {
        let data = vec![7u8; CHUNK_SIZE + 10];
        let mut chunker = ReadChunker::new(&data[..], crate::error::AppError::Io);
        let first = chunker.next_chunk().await.unwrap().unwrap();
        let second = chunker.next_chunk().await.unwrap().unwrap();
        assert_eq!((first.len(), second.len()), (CHUNK_SIZE, 10));
        assert!(chunker.next_chunk().await.unwrap().is_none());
    }
}
