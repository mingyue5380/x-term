//! SMB2/3 文件后端（smb2，纯 Rust）。
//!
//! - 认证：NTLM（用户名/密码/域）；用户名留空时尝试来宾/匿名会话。
//! - 路径：共享内相对路径，`/` 分隔，根为 `""`（与 S3 相同的前端路径模型）。
//! - 传输：`open_file_download` / `create_file_writer` 流式读写，带进度。
//! - 仅支持 SMB 2.0.2 及以上（不支持已废弃的 SMB1）。
//!
//! smb2 的操作需要 `&mut SmbClient` / `&mut Tree`，因此放进 `tokio::sync::Mutex`
//! 串行化；流式下载/上传返回的对象自带连接克隆，可以在释放锁后继续传输。

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use smb2::{ClientConfig, FileDownload, RenameOptions, SmbClient, Tree};
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;

use super::{
    format_modified, join_relative, normalize_input_relative, normalize_relative, ChunkSource,
    FileBackend, FileEntry, FileMeta, PART_SUFFIX, ProgressCb, download_to_local,
    ensure_local_writable, never_cancel,
};
use crate::error::{AppError, AppResult};

/// SMB 下载的数据源：逐块拉取，适配 [`ChunkSource`]。
struct SmbReadSource {
    inner: FileDownload<'static>,
}

#[async_trait]
impl ChunkSource for SmbReadSource {
    async fn next_chunk(&mut self) -> AppResult<Option<Vec<u8>>> {
        self.inner.next_chunk().await.transpose().map_err(smb_err)
    }
}

/// SMB 连接配置（由命令层从 `FileAccount` 构造）。
pub struct SmbConfig {
    pub host: String,
    pub port: u16,
    /// 共享名（对应账号的 `bucket`）。
    pub share: String,
    /// 共享内起始子目录。
    pub base_path: String,
    pub username: String,
    pub password: String,
    pub domain: String,
}

/// SMB 会话：客户端 + 已连接的共享树。
pub struct SmbBackend {
    session: Mutex<SmbSession>,
    root: String,
}

struct SmbSession {
    client: SmbClient,
    tree: Tree,
}

impl SmbBackend {
    pub async fn connect(cfg: SmbConfig) -> AppResult<Self> {
        let host = cfg.host.trim().to_string();
        let share = cfg.share.trim().trim_matches(['/', '\\']).to_string();
        if host.is_empty() {
            return Err(AppError::InvalidInput("SMB 主机不能为空".into()));
        }
        if share.is_empty() {
            return Err(AppError::InvalidInput("SMB 共享名不能为空".into()));
        }
        let port = if cfg.port > 0 { cfg.port } else { 445 };
        // IPv6 字面量在 host:port 里必须加方括号。
        let addr_host = if host.contains(':') && !host.starts_with('[') {
            format!("[{}]", host)
        } else {
            host.clone()
        };
        let config = ClientConfig {
            addr: format!("{}:{}", addr_host, port),
            timeout: Duration::from_secs(10),
            username: cfg.username.trim().to_string(),
            password: cfg.password,
            domain: cfg.domain.trim().to_string(),
            ..Default::default()
        };

        let mut client = tokio::time::timeout(Duration::from_secs(30), SmbClient::connect(config))
            .await
            .map_err(|_| AppError::Storage(format!("SMB 连接 {}:{} 超时", host, port)))?
            .map_err(smb_err)?;

        let tree = client
            .connect_share(&share)
            .await
            .map_err(|e| AppError::Storage(format!("SMB 连接共享 `{}` 失败: {}", share, e)))?;
        let root = normalize_input_relative(&cfg.base_path);
        Ok(Self {
            session: Mutex::new(SmbSession { client, tree }),
            root,
        })
    }
}

#[async_trait]
impl FileBackend for SmbBackend {
    async fn list_dir(&self, path: &str) -> AppResult<Vec<FileEntry>> {
        let p = normalize_relative(path);
        let mut guard = self.session.lock().await;
        let SmbSession { client, tree } = &mut *guard;
        let entries = client.list_directory(tree, &p).await.map_err(smb_err)?;
        Ok(entries
            .into_iter()
            .filter(|e| e.name != "." && e.name != "..")
            .map(|e| FileEntry {
                name: e.name,
                is_dir: e.is_directory,
                size: e.size,
                modified: e.modified.to_system_time().and_then(format_modified),
            })
            .collect())
    }

    async fn stat(&self, path: &str) -> AppResult<FileMeta> {
        let p = normalize_relative(path);
        if p.is_empty() {
            return Ok(FileMeta {
                size: 0,
                is_dir: true,
                modified: None,
            });
        }
        let mut guard = self.session.lock().await;
        let SmbSession { client, tree } = &mut *guard;
        let info = client.stat(tree, &p).await.map_err(smb_err)?;
        Ok(FileMeta {
            size: info.size,
            is_dir: info.is_directory,
            modified: info.modified.to_system_time().and_then(format_modified),
        })
    }

    async fn download(
        &self,
        remote: &str,
        local_path: &Path,
        progress: ProgressCb,
    ) -> AppResult<()> {
        let p = normalize_relative(remote);
        // 先确认目标可写，再开始传。
        ensure_local_writable(local_path).await?;
        // 打开下载后释放会话锁：FileDownload 自带连接克隆，可以边传输边响应其他操作。
        let download = {
            let mut guard = self.session.lock().await;
            let SmbSession { client, tree } = &mut *guard;
            client.open_file_download(tree, &p).await.map_err(smb_err)?
        };
        let total = download.size();

        // 落盘走各后端共用的「临时文件 → 改名」：传输期间目标原封不动，
        // 出错时不再留下半截文件、也不会删掉原来那份（#23）。
        let mut source = SmbReadSource { inner: download };
        download_to_local(local_path, total, &progress, &never_cancel(), &mut source)
            .await
            .map(|_| ())
    }

    async fn upload(&self, local_path: &Path, remote: &str, progress: ProgressCb) -> AppResult<()> {
        // 先传到临时文件，写完后用「替换已存在目标」的改名一步换到位：传输期间目标
        // 原封不动，出错只删临时文件。此前直接写目标路径、失败后再删同一路径——
        // 覆盖上传中途出错，远端原来那份就没了（#23 只修了下载这一侧）。
        let p = normalize_relative(remote);
        let part = format!("{p}{}", PART_SUFFIX);
        let total = tokio::fs::metadata(local_path).await?.len();
        let mut file = tokio::fs::File::open(local_path).await?;

        // 打开写入器后释放会话锁；FileWriter 自带连接克隆并支持流水线写入。
        let mut writer = {
            let mut guard = self.session.lock().await;
            let SmbSession { client, tree } = &mut *guard;
            client
                .create_file_writer(tree, &part)
                .await
                .map_err(smb_err)?
        };

        let mut buf = vec![0u8; 256 * 1024];
        let mut transferred = 0u64;
        // 写入是否已被告知失败：write_chunk 报错时库已经把句柄关掉（它内部置 done
        // 并发 CLOSE），再调 abort() 会对同一个 FileId 关第二次。
        let mut writer_closed = false;
        let result: AppResult<()> = async {
            loop {
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                if let Err(e) = writer.write_chunk(&buf[..n]).await {
                    writer_closed = true;
                    return Err(smb_err(e));
                }
                transferred += n as u64;
                progress(transferred, total);
            }
            Ok(())
        }
        .await;

        // 传输失败：放弃未完成的上传。本地读失败时写入器还开着，关掉它才能删临时
        // 文件；写入本身失败时库已经关了句柄，直接丢弃写入器即可。
        let result = match result {
            Err(e) => {
                if !writer_closed {
                    let _ = writer.abort().await;
                }
                Err(e)
            }
            // finish 关闭文件句柄并等待服务端确认写入；这一步失败同样算上传失败。
            Ok(()) => writer.finish().await.map_err(smb_err),
        };
        let result = match result {
            Err(e) => Err(e),
            Ok(_) => {
                let mut guard = self.session.lock().await;
                let SmbSession { client, tree } = &mut *guard;
                client
                    .rename_with(
                        tree,
                        &part,
                        &p,
                        RenameOptions::new().replace_if_exists(true),
                    )
                    .await
                    .map_err(smb_err)
            }
        };
        if result.is_err() {
            // 尽力删除远端临时文件。
            let mut guard = self.session.lock().await;
            let SmbSession { client, tree } = &mut *guard;
            let _ = client.delete_file(tree, &part).await;
        }
        result
    }

    async fn rename(&self, oldpath: &str, newpath: &str) -> AppResult<()> {
        let from = normalize_relative(oldpath);
        let to = normalize_relative(newpath);
        if from.is_empty() || to.is_empty() {
            return Err(AppError::InvalidInput("SMB 不允许重命名共享根目录".into()));
        }
        let mut guard = self.session.lock().await;
        let SmbSession { client, tree } = &mut *guard;
        client.rename(tree, &from, &to).await.map_err(smb_err)
    }

    async fn mkdir(&self, path: &str) -> AppResult<()> {
        let p = normalize_relative(path);
        if p.is_empty() {
            return Err(AppError::InvalidInput("SMB 共享根目录已存在".into()));
        }
        let mut guard = self.session.lock().await;
        let SmbSession { client, tree } = &mut *guard;
        client.create_directory(tree, &p).await.map_err(smb_err)
    }

    async fn remove_file(&self, path: &str) -> AppResult<()> {
        let p = normalize_relative(path);
        if p.is_empty() {
            return Err(AppError::InvalidInput("拒绝删除 SMB 共享根目录".into()));
        }
        let mut guard = self.session.lock().await;
        let SmbSession { client, tree } = &mut *guard;
        client.delete_file(tree, &p).await.map_err(smb_err)
    }

    async fn remove_dir(&self, path: &str) -> AppResult<()> {
        let p = normalize_relative(path);
        if p.is_empty() {
            return Err(AppError::InvalidInput("拒绝删除 SMB 共享根目录".into()));
        }
        let mut guard = self.session.lock().await;
        let SmbSession { client, tree } = &mut *guard;
        remove_dir_recursive(client, tree, p).await
    }

    async fn root_path(&self) -> AppResult<String> {
        Ok(self.root.clone())
    }

    async fn close(&self) -> AppResult<()> {
        let mut guard = self.session.lock().await;
        let SmbSession { client, tree } = &mut *guard;
        let _ = client.disconnect_share(tree).await;
        Ok(())
    }
}

/// 迭代式递归删除：BFS 收集目录并删除文件/链接，最后按逆序删空目录。
///
/// 不递归进入 junction/symlink——`DirectoryEntry::is_link()` 为 true 时只删链接本身，
/// 避免把链接目标里的文件一起删掉。
async fn remove_dir_recursive(
    client: &mut SmbClient,
    tree: &mut Tree,
    root: String,
) -> AppResult<()> {
    let mut dirs = vec![root];
    let mut idx = 0;
    while idx < dirs.len() {
        let dir = dirs[idx].clone();
        idx += 1;
        let entries = client.list_directory(tree, &dir).await.map_err(smb_err)?;
        for entry in entries {
            if entry.name == "." || entry.name == ".." {
                continue;
            }
            let child = join_relative(&dir, &entry.name);
            if entry.is_link() {
                client.delete_link(tree, &child).await.map_err(smb_err)?;
            } else if entry.is_directory {
                dirs.push(child);
            } else {
                client.delete_file(tree, &child).await.map_err(smb_err)?;
            }
        }
    }
    // BFS 顺序父目录在前，逆序即子目录先删。
    for dir in dirs.iter().rev() {
        client.delete_directory(tree, dir).await.map_err(smb_err)?;
    }
    Ok(())
}

/// 共享根路径的删除护栏（供单测复用）。
#[cfg(test)]
fn is_share_root(path: &str) -> bool {
    crate::file_backend::is_root_path(&normalize_relative(path))
}

fn smb_err(e: smb2::Error) -> AppError {
    AppError::Storage(format!("SMB 错误: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_guard() {
        assert!(is_share_root(""));
        assert!(is_share_root("/"));
        assert!(!is_share_root("/docs"));
        assert!(!is_share_root("docs/"));
    }

    #[test]
    fn path_normalization() {
        assert_eq!(normalize_relative("/docs/a.txt"), "docs/a.txt");
        // 反斜杠是 NFS/SMB 文件名的合法字符，普通路径规范化不替换它。
        assert_eq!(normalize_relative("docs\\a.txt"), "docs\\a.txt");
        // 用户输入（账号起始目录/路径框）才把反斜杠当分隔符。
        assert_eq!(normalize_input_relative("docs\\a.txt"), "docs/a.txt");
        assert_eq!(join_relative("docs", "a.txt"), "docs/a.txt");
        assert_eq!(join_relative("", "a.txt"), "a.txt");
    }
}
