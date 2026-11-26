//! NFSv3 / NFSv4.x 文件后端（nfs-rs，纯 Rust 用户态客户端）。
//!
//! - 无需系统挂载：直接与 portmapper / MOUNT / NFS 服务通信。
//! - 认证：AUTH_SYS（uid/gid）；不支持 RPCSEC_GSS / Kerberos。
//! - 路径：导出内相对路径，`/` 分隔，根为 `""`。
//! - 版本：NFSv3（默认，兼容性最好）或 v4.0/v4.1/v4.2（需服务器支持）。
//!
//! nfs-rs 的 `Mount` 是 `Send + Sync` 且方法只读 `&self`，因此不需要额外加锁。

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use nfs_rs::{Mount, OpenOptions, OPEN_READ, OPEN_WRITE};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use tokio::io::AsyncReadExt;

use super::{
    format_modified, join_relative, normalize_input_relative, normalize_relative, ChunkSource,
    FileBackend, FileEntry, FileMeta, PART_SUFFIX, ProgressCb, download_to_local,
    ensure_local_writable, never_cancel,
};
use crate::error::{AppError, AppResult};

/// NFS 下载的数据源：按偏移量主动拉取，适配 [`ChunkSource`]。
struct NfsReadSource {
    mount: Arc<dyn Mount>,
    fh: Bytes,
    offset: u64,
    chunk: u32,
}

#[async_trait]
impl ChunkSource for NfsReadSource {
    async fn next_chunk(&mut self) -> AppResult<Option<Vec<u8>>> {
        let data = self
            .mount
            .read(self.fh.clone(), self.offset, self.chunk)
            .await
            .map_err(nfs_err)?;
        if data.is_empty() {
            return Ok(None);
        }
        self.offset += data.len() as u64;
        Ok(Some(data.to_vec()))
    }
}

/// NFS 连接配置（由命令层从 `FileAccount` 构造）。
pub struct NfsConfig {
    pub host: String,
    pub port: u16,
    /// 导出路径，如 `/data/share`。
    pub export_path: String,
    /// 导出内起始子目录。
    pub base_path: String,
    /// "3" / "4.0" / "4.1" / "4.2"。
    pub version: String,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub noresvport: bool,
    /// MOUNT 协议端口（NFSv3；None=portmapper 发现）。
    pub mount_port: Option<u16>,
}

/// NFS 会话。
pub struct NfsBackend {
    mount: Arc<dyn Mount>,
    root: String,
}

impl NfsBackend {
    pub async fn connect(cfg: NfsConfig) -> AppResult<Self> {
        let url = build_mount_url(&cfg)?;
        let mount: Arc<dyn Mount> = Arc::from(
            tokio::time::timeout(
                std::time::Duration::from_secs(30),
                nfs_rs::parse_url_and_mount(&url),
            )
            .await
            .map_err(|_| {
                AppError::Storage(format!(
                    "NFS 挂载 {} 超时（导出 `{}`）",
                    cfg.host.trim(),
                    cfg.export_path.trim()
                ))
            })?
            .map_err(nfs_err)?,
        );
        let root = normalize_input_relative(&cfg.base_path);
        Ok(Self { mount, root })
    }

    /// 迭代式递归删除：BFS 收集目录并删文件，最后逆序删空目录（不跟随符号链接）。
    async fn remove_dir_iter(&self, root: &str) -> AppResult<()> {
        let mut dirs = vec![root.to_string()];
        let mut idx = 0;
        while idx < dirs.len() {
            let dir = dirs[idx].clone();
            idx += 1;
            let mut entries = self.mount.readdirplus_path(&dir).await.map_err(nfs_err)?;
            while let Some(item) = entries.next().await {
                let entry = item.map_err(nfs_err)?;
                if entry.file_name == "." || entry.file_name == ".." {
                    continue;
                }
                let child = join_relative(&dir, &entry.file_name);
                let is_dir = match entry.attr.as_ref() {
                    Some(attr) => attr.type_ == 2, // NF3DIR / NFSv4 type=2
                    // READDIRPLUS 未返回属性时补一次 GETATTR，避免把目录当文件删。
                    None => self
                        .mount
                        .getattr_path(&child)
                        .await
                        .map(|a| a.type_ == 2)
                        .unwrap_or(false),
                };
                if is_dir {
                    dirs.push(child);
                } else {
                    self.mount.remove_path(&child).await.map_err(nfs_err)?;
                }
            }
        }
        for dir in dirs.iter().rev() {
            self.mount.rmdir_path(dir).await.map_err(nfs_err)?;
        }
        Ok(())
    }
}

#[async_trait]
impl FileBackend for NfsBackend {
    async fn list_dir(&self, path: &str) -> AppResult<Vec<FileEntry>> {
        let p = normalize_relative(path);
        let mut entries = self.mount.readdirplus_path(&p).await.map_err(nfs_err)?;
        let mut out = Vec::new();
        while let Some(item) = entries.next().await {
            let entry = item.map_err(nfs_err)?;
            if entry.file_name == "." || entry.file_name == ".." {
                continue;
            }
            let attr = entry.attr.as_ref();
            out.push(FileEntry {
                name: entry.file_name,
                is_dir: attr.map(|a| a.type_ == 2).unwrap_or(false),
                size: attr.map(|a| a.filesize).unwrap_or(0),
                modified: attr.and_then(|a| format_modified(a.mtime.to_system_time())),
            });
        }
        Ok(out)
    }

    async fn stat(&self, path: &str) -> AppResult<FileMeta> {
        let p = normalize_relative(path);
        let attr = if p.is_empty() {
            // 导出根：直接对根文件句柄 GETATTR。
            self.mount
                .getattr(self.mount.getfh().await)
                .await
                .map_err(nfs_err)?
        } else {
            self.mount.getattr_path(&p).await.map_err(nfs_err)?
        };
        Ok(FileMeta {
            size: attr.filesize,
            is_dir: attr.type_ == 2,
            modified: format_modified(attr.mtime.to_system_time()),
        })
    }

    async fn download(
        &self,
        remote: &str,
        local_path: &Path,
        progress: ProgressCb,
    ) -> AppResult<()> {
        let p = normalize_relative(remote);
        let total = self
            .mount
            .getattr_path(&p)
            .await
            .map(|a| a.filesize)
            .unwrap_or(0);
        // 先确认目标可写，再开始传。
        ensure_local_writable(local_path).await?;
        let opened = self.mount.open_path(&p, OPEN_READ).await.map_err(nfs_err)?;
        let fh = opened.fh.clone();

        let chunk = self
            .mount
            .get_max_read_size()
            .clamp(64 * 1024, 4 * 1024 * 1024);
        // 落盘走各后端共用的「临时文件 → 改名」：传输期间目标原封不动，
        // 出错时不再留下半截文件、也不会删掉原来那份（#23）。
        let mut source = NfsReadSource {
            mount: Arc::clone(&self.mount),
            fh: fh.clone(),
            offset: 0,
            chunk,
        };
        let result = download_to_local(local_path, total, &progress, &never_cancel(), &mut source)
            .await
            .map(|_| ());

        let _ = self.mount.close(fh).await;
        result
    }

    async fn upload(&self, local_path: &Path, remote: &str, progress: ProgressCb) -> AppResult<()> {
        // 先传到临时文件，写完后改名到位（NFS 的 RENAME 原子地替换已存在的目标）：
        // 传输期间目标原封不动，出错只删临时文件。此前以 truncate 打开目标直接写、
        // 失败后再删同一路径——覆盖上传中途出错，远端原来那份一打开就被清空了
        // （#23 只修了下载这一侧）。
        let p = normalize_relative(remote);
        let part = format!("{p}{}", PART_SUFFIX);
        let total = tokio::fs::metadata(local_path).await?.len();
        let mut file = tokio::fs::File::open(local_path).await?;
        let opened = self
            .mount
            .open_path_with_options(
                &part,
                OpenOptions {
                    access: OPEN_WRITE,
                    create_mode: Some(0o644),
                    truncate: true,
                },
            )
            .await
            .map_err(nfs_err)?;
        let fh = opened.object.fh.clone();
        let chunk = self
            .mount
            .get_max_write_size()
            .clamp(64 * 1024, 4 * 1024 * 1024) as usize;

        let result: AppResult<()> = async {
            let mut offset = 0u64;
            loop {
                let mut buf = vec![0u8; chunk];
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                buf.truncate(n);
                let written =
                    nfs_rs::write_all(self.mount.as_ref(), fh.clone(), offset, Bytes::from(buf))
                        .await
                        .map_err(nfs_err)?;
                if written as usize != n {
                    return Err(AppError::Storage(format!(
                        "NFS 写入不完整: 期望 {} 字节，实际 {} 字节",
                        n, written
                    )));
                }
                offset += n as u64;
                progress(offset, total);
            }
            // 0,0 表示提交整个文件（避免 >4GiB 时 count 截断）。
            self.mount.commit(fh.clone(), 0, 0).await.map_err(nfs_err)?;
            Ok(())
        }
        .await;

        let _ = self.mount.close_stateful(opened).await;
        let result = match result {
            Ok(()) => self.mount.rename_path(&part, &p).await.map_err(nfs_err),
            Err(e) => Err(e),
        };
        if result.is_err() {
            // 尽力删除远端临时文件。
            let _ = self.mount.remove_path(&part).await;
        }
        result
    }

    async fn rename(&self, oldpath: &str, newpath: &str) -> AppResult<()> {
        let from = normalize_relative(oldpath);
        let to = normalize_relative(newpath);
        if from.is_empty() || to.is_empty() {
            return Err(AppError::InvalidInput("NFS 不允许重命名导出根目录".into()));
        }
        self.mount.rename_path(&from, &to).await.map_err(nfs_err)
    }

    async fn mkdir(&self, path: &str) -> AppResult<()> {
        let p = normalize_relative(path);
        if p.is_empty() {
            return Err(AppError::InvalidInput("NFS 导出根目录已存在".into()));
        }
        self.mount
            .mkdir_path(&p, 0o755)
            .await
            .map(|_| ())
            .map_err(nfs_err)
    }

    async fn remove_file(&self, path: &str) -> AppResult<()> {
        let p = normalize_relative(path);
        if p.is_empty() {
            return Err(AppError::InvalidInput("拒绝删除 NFS 导出根目录".into()));
        }
        self.mount.remove_path(&p).await.map_err(nfs_err)
    }

    async fn remove_dir(&self, path: &str) -> AppResult<()> {
        let p = normalize_relative(path);
        if p.is_empty() {
            return Err(AppError::InvalidInput("拒绝删除 NFS 导出根目录".into()));
        }
        self.remove_dir_iter(&p).await
    }

    async fn root_path(&self) -> AppResult<String> {
        Ok(self.root.clone())
    }

    async fn close(&self) -> AppResult<()> {
        let _ = self.mount.umount().await;
        Ok(())
    }
}

/// 构建 nfs-rs 的挂载 URL。
///
/// 格式：`nfs://host:port/export?version=...&uid=...&gid=...&noresvport=true&mountport=...`
/// 导出路径按段 percent-encode（nfs-rs 只解码一次；字面 `%` 需写成 `%25`）。
fn build_mount_url(cfg: &NfsConfig) -> AppResult<String> {
    let host = cfg.host.trim();
    if host.is_empty() {
        return Err(AppError::InvalidInput("NFS 主机不能为空".into()));
    }
    let version = match cfg.version.trim() {
        "" => "3",
        v @ ("3" | "4.0" | "4.1" | "4.2") => v,
        other => {
            return Err(AppError::InvalidInput(format!(
                "不支持的 NFS 版本 `{}`（可选 3 / 4.0 / 4.1 / 4.2）",
                other
            )))
        }
    };
    let port = if cfg.port > 0 { cfg.port } else { 2049 };
    // IPv6 字面量必须加方括号。
    let host_part = if host.contains(':') && !host.starts_with('[') {
        format!("[{}]", host)
    } else {
        host.to_string()
    };
    let export = normalize_input_relative(cfg.export_path.trim());
    let encoded_path = if export.is_empty() {
        "/".to_string()
    } else {
        let mut parts = Vec::new();
        for seg in export.split('/') {
            if seg.is_empty() {
                continue;
            }
            parts.push(utf8_percent_encode(seg, NON_ALPHANUMERIC).to_string());
        }
        format!("/{}", parts.join("/"))
    };

    let mut url = format!(
        "nfs://{}:{}{}?version={}",
        host_part, port, encoded_path, version
    );
    if let Some(uid) = cfg.uid {
        url.push_str(&format!("&uid={}", uid));
    }
    if let Some(gid) = cfg.gid {
        url.push_str(&format!("&gid={}", gid));
    }
    if cfg.noresvport {
        url.push_str("&noresvport=true");
    }
    if let Some(mount_port) = cfg.mount_port.filter(|p| *p > 0) {
        url.push_str(&format!("&mountport={}", mount_port));
    }
    Ok(url)
}

fn nfs_err(e: nfs_rs::NfsError) -> AppError {
    AppError::Storage(format!("NFS 错误: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> NfsConfig {
        NfsConfig {
            host: "nas.local".into(),
            port: 2049,
            export_path: "/data/share".into(),
            base_path: String::new(),
            version: "3".into(),
            uid: None,
            gid: None,
            noresvport: false,
            mount_port: None,
        }
    }

    #[test]
    fn url_basic() {
        let url = build_mount_url(&cfg()).unwrap();
        assert_eq!(url, "nfs://nas.local:2049/data/share?version=3");
    }

    #[test]
    fn url_options_and_escaping() {
        let cfg = NfsConfig {
            export_path: "/my share/测试".into(),
            version: "4.1".into(),
            uid: Some(1000),
            gid: Some(1001),
            noresvport: true,
            mount_port: Some(20048),
            ..cfg()
        };
        let url = build_mount_url(&cfg).unwrap();
        assert!(url.starts_with("nfs://nas.local:2049/my%20share/"), "{url}");
        assert!(url.contains("version=4.1"));
        assert!(url.contains("uid=1000"));
        assert!(url.contains("gid=1001"));
        assert!(url.contains("noresvport=true"));
        assert!(url.contains("mountport=20048"));
    }

    #[test]
    fn url_ipv6_and_defaults() {
        let cfg = NfsConfig {
            host: "fd00::1".into(),
            port: 0,
            export_path: "/".into(),
            ..cfg()
        };
        let url = build_mount_url(&cfg).unwrap();
        assert_eq!(url, "nfs://[fd00::1]:2049/?version=3");
    }

    #[test]
    fn invalid_version_rejected() {
        let cfg = NfsConfig {
            version: "5".into(),
            ..cfg()
        };
        assert!(build_mount_url(&cfg).is_err());
    }

    #[test]
    fn root_guards() {
        assert!(crate::file_backend::is_root_path(""));
        assert!(crate::file_backend::is_root_path("/"));
    }
}
