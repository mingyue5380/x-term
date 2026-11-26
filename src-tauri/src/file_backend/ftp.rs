//! FTP / FTPS 文件后端（suppaftp，tokio 异步实现）。
//!
//! - 传输模式：被动模式 + 二进制（服务器不支持 MLSD 时回退 LIST 解析）。
//! - 加密：显式 FTPS（AUTH TLS，默认 21）与隐式 FTPS（TLS 握手即开始，默认 990）。
//!   默认用系统根证书严格校验；自签名/内网证书可在账号里勾选「接受无效证书」。
//! - 认证：用户名/密码；用户名留空时按匿名登录（anonymous / anonymous@）。
//!
//! suppaftp 的控制连接是单条的，所有命令用 `tokio::sync::Mutex` 串行化；
//! 文件名/目录名按 UTF-8 处理（suppaftp 默认使用 UTF-8 编码）。

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use suppaftp::list::{File as FtpFile, ListParser};
use suppaftp::tokio::{AsyncRustlsConnector, AsyncRustlsFtpStream};
use suppaftp::types::FileType;
use suppaftp::FtpError;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use super::{
    format_modified, is_root_path, join_absolute, Downloaded, FileBackend, FileEntry, FileMeta,
    PART_SUFFIX, ProgressCb, ReadChunker, download_to_temp, ensure_local_writable, never_cancel,
};
use crate::error::{AppError, AppResult};

/// FTP 连接配置（由命令层从 `FileAccount` 构造）。
pub struct FtpConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub base_path: String,
    /// true = FTPS（TLS），false = 明文 FTP。
    pub secure: bool,
    /// FTPS：true = 隐式（990），false = 显式 AUTH TLS。
    pub implicit_tls: bool,
    /// FTPS：接受无效/自签名证书。
    pub accept_invalid_certs: bool,
}

/// FTP 会话（控制连接 + 登录后的根路径）。
pub struct FtpBackend {
    stream: Mutex<AsyncRustlsFtpStream>,
    root: String,
}

impl FtpBackend {
    /// 建立连接、完成登录/加密并切换到初始目录。
    pub async fn connect(cfg: FtpConfig) -> AppResult<Self> {
        let host = cfg.host.trim().to_string();
        if host.is_empty() {
            return Err(AppError::InvalidInput("FTP 主机不能为空".into()));
        }
        let port = if cfg.port > 0 {
            cfg.port
        } else if cfg.secure && cfg.implicit_tls {
            990
        } else {
            21
        };
        // IPv6 字面量在 host:port 里必须加方括号；TLS ServerName 则不能带括号。
        let addr_host = if host.contains(':') && !host.starts_with('[') {
            format!("[{}]", host)
        } else {
            host.clone()
        };
        let tls_host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let addr = format!("{}:{}", addr_host, port);
        let addr_for_err = addr.clone();
        let secure = cfg.secure;
        let implicit = cfg.implicit_tls;
        // 只构建一次 TLS 连接器：显式/隐式/数据通道共用同一份配置。
        let connector = if secure {
            Some(tls_connector(cfg.accept_invalid_certs)?)
        } else {
            None
        };

        // `connect_secure_implicit` 在 suppaftp 里由 `deprecated` 特性门控（隐式 FTPS
        // 本身已过时，但企业内网仍有部署）。
        #[allow(deprecated)]
        let connect_fut = async move {
            if secure {
                let conn = connector
                    .ok_or_else(|| AppError::Storage("FTPS TLS 连接器初始化失败".into()))?;
                if implicit {
                    AsyncRustlsFtpStream::connect_secure_implicit(addr.as_str(), conn, &tls_host)
                        .await
                        .map_err(ftp_err)
                } else {
                    let plain = AsyncRustlsFtpStream::connect(addr.as_str())
                        .await
                        .map_err(ftp_err)?;
                    plain.into_secure(conn, &tls_host).await.map_err(ftp_err)
                }
            } else {
                AsyncRustlsFtpStream::connect(addr.as_str())
                    .await
                    .map_err(ftp_err)
            }
        };

        let mut stream = tokio::time::timeout(Duration::from_secs(30), connect_fut)
            .await
            .map_err(|_| AppError::Storage(format!("FTP 连接 {} 超时", addr_for_err)))??;

        // 用户名留空 → 匿名登录（FTP 惯例）。
        let anonymous = cfg.username.trim().is_empty();
        let user = if anonymous {
            "anonymous"
        } else {
            cfg.username.trim()
        };
        let pass = if anonymous {
            "anonymous@"
        } else {
            cfg.password.as_str()
        };
        stream
            .login(user, pass)
            .await
            .map_err(|e| AppError::Auth(format!("FTP 登录失败: {}", e)))?;
        // 文件浏览/传输一律二进制，避免 ASCII 模式改写行尾。
        stream
            .transfer_type(FileType::Binary)
            .await
            .map_err(ftp_err)?;

        // FTP 路径统一用 `/`；表单里手输的 Windows 风格反斜杠转成 `/`。
        let base_path = cfg.base_path.trim().replace('\\', "/");
        if !base_path.is_empty() {
            stream.cwd(&base_path).await.map_err(|e| {
                AppError::Storage(format!("FTP 切换初始目录 `{}` 失败: {}", base_path, e))
            })?;
        }
        let root = stream.pwd().await.map_err(ftp_err)?;
        let root = if root.trim().is_empty() {
            "/".to_string()
        } else {
            root
        };
        Ok(Self {
            stream: Mutex::new(stream),
            root,
        })
    }

    /// 列出目录并解析为统一条目。MLSD 优先（机器可读），失败回退 LIST。
    async fn list_entries(
        stream: &mut AsyncRustlsFtpStream,
        path: &str,
    ) -> AppResult<Vec<FileEntry>> {
        let p = path.trim();
        let opt = if p.is_empty() { None } else { Some(p) };

        // 先试 MLSD：支持它的服务器返回稳定格式（type/size/modify）。
        if let Ok(lines) = stream.mlsd(opt).await {
            let parsed = parse_mlsd_lines(&lines);
            // 空目录（lines 为空）或全部解析成功 → 用 MLSD 结果；
            // 全部解析失败（服务器返回怪异格式）则继续尝试 LIST。
            if lines.is_empty() || !parsed.is_empty() {
                return Ok(parsed);
            }
        }

        let lines = stream.list(opt).await.map_err(ftp_err)?;
        let entries = parse_list_lines(&lines);
        if entries.is_empty() && !lines.is_empty() {
            return Err(AppError::Storage(
                "FTP 目录列表格式无法解析（服务器返回了非标准的 LIST 输出）".into(),
            ));
        }
        Ok(entries)
    }

    /// 取一条路径的元信息：MLST 是标准路径；部分服务器未实现，回退为列出父目录
    /// 后查找。找不到返回 `NotFound`（父目录也列不出来时是别的错误）。
    async fn stat_path(stream: &mut AsyncRustlsFtpStream, path: &str) -> AppResult<FileMeta> {
        if let Ok(line) = stream.mlst(Some(path)).await {
            if let Ok(f) = ListParser::parse_mlst(&line) {
                return Ok(file_meta(&f));
            }
        }

        let parent = ftp_parent(path);
        let name = ftp_basename(path);
        let entries = Self::list_entries(stream, &parent).await?;
        match entries.into_iter().find(|e| e.name == name) {
            Some(e) => Ok(FileMeta {
                size: e.size,
                is_dir: e.is_dir,
                modified: e.modified,
            }),
            None => Err(AppError::NotFound(format!("FTP 路径不存在: {}", path))),
        }
    }
}

#[async_trait]
impl FileBackend for FtpBackend {
    async fn list_dir(&self, path: &str) -> AppResult<Vec<FileEntry>> {
        let mut stream = self.stream.lock().await;
        Self::list_entries(&mut stream, path).await
    }

    async fn stat(&self, path: &str) -> AppResult<FileMeta> {
        if is_root_path(path) {
            return Ok(FileMeta {
                size: 0,
                is_dir: true,
                modified: None,
            });
        }
        let mut stream = self.stream.lock().await;
        Self::stat_path(&mut stream, path).await
    }

    async fn download(
        &self,
        remote: &str,
        local_path: &Path,
        progress: ProgressCb,
    ) -> AppResult<()> {
        let mut stream = self.stream.lock().await;
        let total = stream.size(remote).await.map(|n| n as u64).unwrap_or(0);

        // 先确认目标可写，再开始传。
        ensure_local_writable(local_path).await?;
        let mut data = stream.retr_as_stream(remote).await.map_err(ftp_err)?;
        // 落盘走各后端共用的「临时文件 → 改名」：传输期间目标原封不动，出错时不再
        // 留下半截文件、也不会删掉原来那份（#23）。收尾应答（226）读成功后才提交。
        let remote_name = remote.to_string();
        let mut source = ReadChunker::new(&mut data, move |e| {
            AppError::Storage(format!("FTP 下载读取失败（{}）: {}", remote_name, e))
        });
        let staged = match download_to_temp(local_path, total, &progress, &never_cancel(), &mut source)
            .await?
        {
            Downloaded::Cancelled => return Ok(()),
            Downloaded::Staged(staged) => staged,
        };
        data.finish().await.map_err(ftp_err)?;
        staged.commit().await
    }

    async fn upload(&self, local_path: &Path, remote: &str, progress: ProgressCb) -> AppResult<()> {
        // 先传到临时文件，全部写完再改名到位：传输期间目标原封不动，出错只清理
        // 临时文件。此前直接 STOR 到目标路径、失败后再 DELE 同一路径——覆盖上传
        // 中途断线或磁盘满，远端原来那份就没了（#23 只修了下载这一侧）。
        let part = format!("{remote}{}", PART_SUFFIX);
        let total = tokio::fs::metadata(local_path).await?.len();
        let mut file = tokio::fs::File::open(local_path).await?;
        let mut stream = self.stream.lock().await;
        // 目标若已存在，必须是普通文件。不先拦下目录的话：个别服务端允许给目录
        // 改名，后面「目标已存在」的覆盖流程会把整个目录挪走、让上传的文件顶替它
        // 的名字。查不到目标（不存在）或查不了（Unknown）都不影响上传本身。
        let target = Self::stat_path(&mut stream, remote).await;
        if matches!(&target, Ok(meta) if meta.is_dir) {
            return Err(AppError::InvalidInput(format!(
                "FTP 目标 `{remote}` 是目录，不能作为上传目标"
            )));
        }

        let sent: AppResult<()> = async {
            let mut data = stream.put_with_stream(&part).await.map_err(ftp_err)?;
            let mut buf = vec![0u8; 64 * 1024];
            let mut transferred = 0u64;
            loop {
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                data.write_all(&buf[..n]).await.map_err(|e| {
                    AppError::Storage(format!("FTP 上传写入失败（{}）: {}", remote, e))
                })?;
                transferred += n as u64;
                progress(transferred, total);
            }
            // 收尾应答（226）读成功才算服务端认可这次传输（磁盘满等在这里报 451/552）。
            data.finish().await.map_err(ftp_err)
        }
        .await;

        let result = match sent {
            Ok(()) => rename_upload_into_place(&mut stream, &part, remote, &target).await,
            Err(e) => Err(e),
        };
        if result.is_err() {
            // 尽力删除远端临时文件；控制连接若已不可用则忽略。
            let _ = stream.rm(&part).await;
        }
        result
    }

    async fn rename(&self, oldpath: &str, newpath: &str) -> AppResult<()> {
        let mut stream = self.stream.lock().await;
        stream.rename(oldpath, newpath).await.map_err(ftp_err)
    }

    async fn mkdir(&self, path: &str) -> AppResult<()> {
        if is_root_path(path) {
            return Err(AppError::InvalidInput("FTP 根目录已存在".into()));
        }
        let mut stream = self.stream.lock().await;
        stream.mkdir(path).await.map_err(ftp_err)
    }

    async fn remove_file(&self, path: &str) -> AppResult<()> {
        if is_root_path(path) {
            return Err(AppError::InvalidInput("拒绝删除 FTP 根目录".into()));
        }
        let mut stream = self.stream.lock().await;
        stream.rm(path).await.map_err(ftp_err)
    }

    async fn remove_dir(&self, path: &str) -> AppResult<()> {
        if is_root_path(path) {
            return Err(AppError::InvalidInput("拒绝删除 FTP 根目录".into()));
        }
        let mut stream = self.stream.lock().await;
        remove_dir_recursive(&mut stream, path.to_string()).await
    }

    async fn root_path(&self) -> AppResult<String> {
        Ok(self.root.clone())
    }

    async fn close(&self) -> AppResult<()> {
        let mut stream = self.stream.lock().await;
        // 服务器已断开时 QUIT 失败属正常；连接随 stream drop 一并释放。
        let _ = stream.quit().await;
        Ok(())
    }
}

/// 把上传完的临时文件改名到目标路径。
///
/// 多数 FTP 服务端的 RNFR/RNTO 与 POSIX 语义一致，直接替换已存在的目标。少数实现
/// （如 IIS）在目标已存在时拒绝改名；此时走下面的**非破坏性**顺序：旧目标先挪到
/// 备份名 → 新文件改名到位 → 删备份。任何一步失败都把备份挪回原名，用户原来的
/// 文件不会丢。其它错误原样返回，不动旧目标（与 SFTP 上传的同一流程一致）。
///
/// `target` 是上传前查到的目标元信息：只有「目标确认是已存在的普通文件」且服务端
/// 以 5xx 永久拒绝改名时才走备份顺序。目标查不到、查不了、或不是普通文件时一律
/// 原样返回错误——宁可这次上传失败，也不冒险挪动不确定的东西。
async fn rename_upload_into_place(
    stream: &mut AsyncRustlsFtpStream,
    from: &str,
    to: &str,
    target: &AppResult<FileMeta>,
) -> AppResult<()> {
    // 统一成 String：rename 的两个路径参数是同一个泛型，混用不同生命周期的 &str
    // 无法推断。
    let (from, to) = (from.to_string(), to.to_string());
    let err = match stream.rename(from.clone(), to.clone()).await {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    let target_is_file = matches!(target, Ok(meta) if !meta.is_dir);
    let refused_permanently = match &err {
        FtpError::UnexpectedResponse(resp) => is_permanent_refusal(&resp.body, resp.status.code()),
        // 连接类错误（对端断开、超时）：不是拒绝，原样返回。
        _ => false,
    };
    if !(target_is_file && refused_permanently) {
        return Err(ftp_err(err));
    }
    let backup = format!("{to}{}.old", PART_SUFFIX);
    // 上次中途失败可能留下同名备份；这类服务端不允许改名覆盖已有的名字，先删掉。
    let _ = stream.rm(&backup).await;
    stream
        .rename(to.clone(), backup.clone())
        .await
        .map_err(ftp_err)?;
    if let Err(e) = stream.rename(from.clone(), to.clone()).await {
        // 新文件没能就位：把旧目标挪回原名，不让用户原来的文件丢掉。
        let restored = stream.rename(backup.clone(), to.clone()).await;
        return match restored {
            // 备份没挪回去：旧内容仍在备份名下，把路径告诉用户。
            Err(restore_err) => Err(AppError::Storage(format!(
                "FTP 上传 `{to}` 失败: {e}；且原文件未能恢复（旧内容仍在 `{backup}`）: {restore_err}"
            ))),
            Ok(()) => Err(ftp_err(e)),
        };
    }
    // 备份删不掉只留一个残件，不影响结果。
    let _ = stream.rm(&backup).await;
    Ok(())
}

/// 改名失败是否属于服务端的永久拒绝（5xx）。
///
/// 状态码优先取应答正文开头三位：`Status` 是固定枚举，表外的码（如 554）会归成
/// `Unknown = 0`，只看枚举会漏掉。取不到正文时退回枚举值。
fn is_permanent_refusal(body: &[u8], fallback_code: u32) -> bool {
    let code = body
        .get(..3)
        .and_then(|head| std::str::from_utf8(head).ok())
        .and_then(|head| head.parse::<u32>().ok())
        .unwrap_or(fallback_code);
    (500..600).contains(&code)
}

/// 递归删除目录（FTP 的 RMD 只能删空目录）。
fn remove_dir_recursive<'a>(
    stream: &'a mut AsyncRustlsFtpStream,
    path: String,
) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'a>> {
    Box::pin(async move {
        let entries = FtpBackend::list_entries(stream, &path).await?;
        for entry in entries {
            let child = join_absolute(&path, &entry.name);
            if entry.is_dir {
                remove_dir_recursive(stream, child).await?;
            } else {
                stream.rm(&child).await.map_err(ftp_err)?;
            }
        }
        stream.rmdir(&path).await.map_err(ftp_err)
    })
}

/// 解析 MLSD 行；跳过 `.` / `..`、无 facts 的噪声行和无法解析的行。
fn parse_mlsd_lines(lines: &[String]) -> Vec<FileEntry> {
    lines
        .iter()
        // RFC 3659 §7.2：entry = [facts] SP pathname。合法条目要么带 `;` 结尾的
        // facts，要么以空格开头（无 facts）。其它行（如服务器横幅/调试文本）丢弃。
        .filter(|line| line.starts_with(' ') || line.contains(';'))
        .filter_map(|line| ListParser::parse_mlsd(line).ok())
        .filter(|f| f.name() != "." && f.name() != "..")
        .map(file_entry)
        .collect()
}

/// 解析 LIST 行（先 POSIX，再 DOS）；跳过 `total N` 等无法解析的行。
fn parse_list_lines(lines: &[String]) -> Vec<FileEntry> {
    lines
        .iter()
        .filter_map(|line| {
            ListParser::parse_posix(line)
                .or_else(|_| ListParser::parse_dos(line))
                .ok()
        })
        .filter(|f| f.name() != "." && f.name() != "..")
        .map(file_entry)
        .collect()
}

fn file_entry(f: FtpFile) -> FileEntry {
    FileEntry {
        name: f.name().to_string(),
        is_dir: f.file_type().is_directory(),
        size: f.size() as u64,
        modified: format_modified(f.modified()),
    }
}

fn file_meta(f: &FtpFile) -> FileMeta {
    FileMeta {
        size: f.size() as u64,
        is_dir: f.file_type().is_directory(),
        modified: format_modified(f.modified()),
    }
}

/// 绝对路径的父目录：`/a/b` → `/a`，`/a` → `/`，`a` → `.`。
fn ftp_parent(path: &str) -> String {
    let p = path.trim_end_matches('/');
    if p.is_empty() {
        return "/".to_string();
    }
    match p.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => p[..i].to_string(),
        None => ".".to_string(),
    }
}

/// 绝对路径的最后一段。
fn ftp_basename(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .to_string()
}

fn ftp_err(e: FtpError) -> AppError {
    AppError::Storage(format!("FTP 错误: {}", e))
}

/// 构建 rustls 客户端配置：
/// - 默认：系统信任根 + 标准链/主机名校验；
/// - `accept_invalid = true`：不校验证书（自签名 NAS/内网 FTPS）。
///
/// 必须显式指定 ring provider（依赖树里 aws-lc-rs 与 ring 同时启用，
/// rustls 无法自动确定进程级 provider，`ClientConfig::builder()` 会在运行时 panic）。
fn tls_connector(accept_invalid: bool) -> AppResult<AsyncRustlsConnector> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| AppError::Storage(format!("FTPS TLS 配置失败: {}", e)))?;

    let config = if accept_invalid {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertVerifier))
            .with_no_client_auth()
    } else {
        let mut roots = rustls::RootCertStore::empty();
        for cert in rustls_native_certs::load_native_certs().certs {
            let _ = roots.add(cert);
        }
        if roots.is_empty() {
            log::warn!("[ftp] 系统根证书为空，FTPS 严格校验可能失败；可勾选「接受无效证书」");
        }
        builder.with_root_certificates(roots).with_no_client_auth()
    };

    Ok(AsyncRustlsConnector::from(
        tokio_rustls::TlsConnector::from(Arc::new(config)),
    ))
}

/// 不校验任何服务器证书（仅用户显式勾选时使用）。
#[derive(Debug)]
struct NoCertVerifier;

impl rustls::client::danger::ServerCertVerifier for NoCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA1,
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA384,
            rustls::SignatureScheme::RSA_PKCS1_SHA512,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::ECDSA_NISTP521_SHA512,
            rustls::SignatureScheme::ED25519,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA512,
        ]
    }
}

// 让 rustls 的 poll 相关类型在编译期确认 Send（FtpBackend 需要进 AppState）。
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<FtpBackend>();
};

#[cfg(test)]
mod tests {
    use super::*;

    /// 改名失败的 5xx 判定以应答正文开头三位为准：`Status` 是固定枚举，表外的码
    /// （如 554）会归成 Unknown = 0，只看枚举会漏掉。
    #[test]
    fn permanent_refusal_reads_code_from_body() {
        // 表内的 550：正文与枚举一致。
        assert!(is_permanent_refusal(b"550 Rename failed.", 550));
        // 表外的 554：枚举是 Unknown(0)，正文才是真实状态码。
        assert!(is_permanent_refusal(b"554 File exists", 0));
        // 4xx 是临时性错误；没有正文（枚举也为 0）不算永久拒绝。
        assert!(!is_permanent_refusal(b"450 busy", 450));
        assert!(!is_permanent_refusal(b"", 0));
        // 正文不是数字时退回枚举值。
        assert!(is_permanent_refusal(b"garbage", 550));
    }

    #[test]
    fn parse_mlsd_line() {
        let lines = vec![
            "type=dir;modify=20260101123045; pub".to_string(),
            "type=file;size=1234;modify=20260102120000; a.txt".to_string(),
            "type=cdir; .".to_string(),
            "type=pdir; ..".to_string(),
            "garbage".to_string(),
        ];
        let entries = parse_mlsd_lines(&lines);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "pub");
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].name, "a.txt");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[1].size, 1234);
        assert!(entries[1].modified.is_some());
    }

    #[test]
    fn parse_posix_list_line() {
        let lines = vec![
            "total 4".to_string(),
            "-rw-r--r-- 1 user group 42 Nov 5 13:46 example.txt".to_string(),
            "drwxr-xr-x 2 user group 4096 Nov 6 2025 docs".to_string(),
        ];
        let entries = parse_list_lines(&lines);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "example.txt");
        assert_eq!(entries[0].size, 42);
        assert!(!entries[0].is_dir);
        assert_eq!(entries[1].name, "docs");
        assert!(entries[1].is_dir);
    }

    #[test]
    fn absolute_path_helpers() {
        assert_eq!(ftp_parent("/a/b"), "/a");
        assert_eq!(ftp_parent("/a"), "/");
        assert_eq!(ftp_parent("/"), "/");
        assert_eq!(ftp_parent("a"), ".");
        assert_eq!(ftp_basename("/a/b.txt"), "b.txt");
        assert_eq!(ftp_basename("/a/"), "a");
        assert!(is_root_path("/"));
        assert!(is_root_path(""));
        assert!(!is_root_path("/a"));
    }
}
