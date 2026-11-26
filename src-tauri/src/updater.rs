//! 应用自更新模块（自定义更新器）。
//!
//! 面向自建服务器的更新方案，不依赖 Windows 代码签名证书，安全边界由三条硬性约束构成：
//! 1. **只走 https**：清单地址与安装包地址必须是 `https://`，重定向落到非 https 一律拒绝。
//! 2. **清单必须签名**：用内置 Ed25519 公钥校验 `signature`，签名覆盖 `version` 与 `sha256`。
//!    服务器或对象存储被篡改时，攻击者拿不到私钥，既推不了伪造的安装包，也无法拿旧版
//!    合法签名把用户降级。`sha256` 必填，下载后逐字节校验。
//! 3. **只执行自己下载的文件**：安装不接受前端传入的路径，只认后端登记的、落在数据目录
//!    `updates/` 下且校验通过的安装包；安装前再复验一次 sha256。
//!
//! 流程：
//! 1. [`check`]：从清单 URL 拉取 [`UpdateManifest`]，验签后与当前版本比对，返回是否有新版。
//! 2. [`download`]：流式下载安装包到本地，边下载边 emit 进度事件，校验 sha256 后登记为待安装。
//! 3. [`install_and_exit`]：复验登记的安装包，拉起安装器（NSIS）并退出当前进程。
//!
//! 清单格式（JSON，由 `scripts/build-update.py` 生成并签名）：
//! ```json
//! { "version": "0.2.0", "notes": "…", "url": "https://…/setup.exe",
//!   "sha256": "…", "signature": "…" }
//! ```
//!
//! # 按平台选清单
//!
//! 每个平台一份清单文件，格式相同，放在同一目录：Windows 读 `update.json`（配置的
//! 地址本身），macOS 读 `update-darwin-x86_64.json` / `update-darwin-aarch64.json`
//! （见 [`platform_manifest_suffix`]）。验签、比版本、下载、校验在各平台上是同一套
//! 流程；只有最后一步安装目前只实现了 Windows（macOS 上点安装会提示手动安装）。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ed25519_dalek::{Signature, VerifyingKey};
use futures::StreamExt;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::AppHandle;
use tokio::io::AsyncWriteExt;

use crate::error::{AppError, AppResult};
use crate::events::{self, UpdateProgressEvent};

/// 更新清单签名公钥：Ed25519 公钥原始 32 字节的 base64。对应私钥由发布机本地的
/// `scripts/update_sign.py` 保管，不随源码、安装包分发。换钥前必须先发布一版内置
/// 新公钥的客户端，否则老客户端会拒绝新清单。
pub const UPDATE_PUBKEY: &str = "689RlcfG64uZj78YkmSSrDj9OPbw7aCtM1GDtYF2orY=";

/// 清单请求的总超时上限（含响应体读取；清单体积很小，30s 足够）。
/// 安装包下载**不能**用总超时——大文件在慢速网络下需要数分钟，总超时会把
/// 下载强制中断，见 [`DOWNLOAD_READ_TIMEOUT`] 与 [`DOWNLOAD_HTTP`]。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// 安装包下载的读闲置超时：两次收到数据之间的最大间隔。
/// 只限制"连接建立时间 + 数据闲置时间"，不限制总下载时长，
/// 既防服务器挂起（slowloris），又不误杀慢速大文件下载。
const DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// 进度事件节流：累计下载超过该字节数才再次 emit（避免刷屏）。
const PROGRESS_EMIT_INTERVAL: u64 = 128 * 1024;

/// 重定向跳数上限（与 reqwest 默认策略一致）。
const MAX_REDIRECTS: usize = 10;

/// 清单请求的 HTTP 客户端（rustls，连接池复用；小响应，总超时合理）。
static HTTP: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(https_only_redirect())
        .user_agent(concat!("X-Term/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("构建 reqwest 客户端失败")
});

/// 安装包下载专用客户端：只设连接超时与读闲置超时，**不设总超时**——
/// 几十 MB 的安装包在普通网速下下载必然超过 30s，总超时会使更新功能不可用。
static DOWNLOAD_HTTP: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .connect_timeout(REQUEST_TIMEOUT)
        .read_timeout(DOWNLOAD_READ_TIMEOUT)
        .redirect(https_only_redirect())
        .user_agent(concat!("X-Term/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("构建 reqwest 下载客户端失败")
});

// ===========================================================================
// 地址约束
// ===========================================================================

/// 校验更新相关地址：必须是带主机名的 `https://` 绝对地址。
///
/// 明文 http 下清单与安装包都可被中间人替换，这里不做任何放行；已保存的 http
/// 更新源在检查更新时同样会被拒绝。
pub fn require_https(raw: &str, what: &str) -> AppResult<reqwest::Url> {
    let url = reqwest::Url::parse(raw.trim())
        .map_err(|e| AppError::Update(format!("{}不是合法的 URL: {}", what, e)))?;
    if url.scheme() != "https" {
        return Err(AppError::Update(format!(
            "{}必须使用 https（当前为 {}）",
            what,
            url.scheme()
        )));
    }
    if url.host_str().unwrap_or("").is_empty() {
        return Err(AppError::Update(format!("{}缺少主机名", what)));
    }
    Ok(url)
}

/// 重定向策略：只跟随仍在 https 上的跳转，且最多 [`MAX_REDIRECTS`] 跳。
/// 用 reqwest 默认策略时，服务器一个 302 就能把请求降级到明文 http。
fn https_only_redirect() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.url().scheme() != "https" {
            attempt.error("重定向目标不是 https 地址")
        } else if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error("重定向次数过多")
        } else {
            attempt.follow()
        }
    })
}

// ===========================================================================
// 清单
// ===========================================================================

/// 更新清单：自建服务器上的 `update.json`。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateManifest {
    /// 远端最新版本号（如 `0.2.0`）。
    pub version: String,
    /// 更新日志 / 发布说明（可含多行）。
    #[serde(default)]
    pub notes: String,
    /// 安装包下载地址（必须是 https）。
    pub url: String,
    /// 安装包 sha256（十六进制）。必填，下载后据此校验。
    #[serde(default, deserialize_with = "empty_if_null")]
    pub sha256: String,
    /// 清单签名：对 [`signed_message`]（版本号 + sha256）的 Ed25519 签名，base64。必填。
    #[serde(default, deserialize_with = "empty_if_null")]
    pub signature: String,
}

/// 与 `#[serde(default)]` 配套，把显式的 `null` 也当作"未提供"（旧清单的 sha256 常写成 null）。
fn empty_if_null<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}

/// 比较两个 `x.y.z` 形式的版本号，判断 `remote` 是否严格大于 `current`。
///
/// 逐段按数值比较；段数不足按 0 处理；无法解析的段按 0 处理。
/// 这样 `0.10.0 > 0.9.0` 成立，且对带前缀（如 `v0.2.0`）也能容错。
pub fn is_newer(remote: &str, current: &str) -> bool {
    fn parse(v: &str) -> Vec<u64> {
        v.trim()
            .trim_start_matches(['v', 'V'])
            .split('.')
            .map(|s| s.trim().parse::<u64>().unwrap_or(0))
            .collect()
    }
    let r = parse(remote);
    let c = parse(current);
    let len = r.len().max(c.len());
    for i in 0..len {
        let ri = *r.get(i).unwrap_or(&0);
        let ci = *c.get(i).unwrap_or(&0);
        if ri != ci {
            return ri > ci;
        }
    }
    false
}

/// 拉取清单并比对版本。
///
/// - 返回 `Ok(Some(manifest))`：有可用更新（清单已验签、地址合法）；
/// - 返回 `Ok(None)`：清单可达但当前已是最新；
/// - 返回 `Err`：网络 / 解析 / 验签失败。
pub async fn check(manifest_url: &str, current_version: &str) -> AppResult<Option<UpdateManifest>> {
    let url = require_https(manifest_url, "更新清单地址")?;
    // 报错里带上文件名：macOS 读的是平台专用的清单，服务器漏发时用户能直接看出
    // 缺的是哪一个文件，而不是对着一个 404 猜。
    let file = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .unwrap_or("");
    let resp = HTTP
        .get(url.clone())
        .send()
        .await
        .map_err(|e| AppError::Update(format!("请求更新清单失败（{file}）: {}", e)))?;
    if !resp.status().is_success() {
        return Err(AppError::Update(format!(
            "更新清单返回状态码 {}（{file}）",
            resp.status()
        )));
    }
    let manifest: UpdateManifest = resp
        .json()
        .await
        .map_err(|e| AppError::Update(format!("解析更新清单失败: {}", e)))?;
    manifest.verify_signature()?;
    // 安装包地址不合法要在"检查更新"这一步就报出来，而不是等用户点了「立即更新」才失败。
    require_https(&manifest.url, "安装包地址")?;
    if is_newer(&manifest.version, current_version) {
        Ok(Some(manifest))
    } else {
        Ok(None)
    }
}

// ===========================================================================
// 签名
// ===========================================================================

/// 清单中参与签名的内容：领域前缀 + 版本号 + 安装包 sha256。
///
/// - 前缀 `X-Term-update-v1` 把签名与其他用途的 Ed25519 签名隔开，避免跨协议重放；
/// - `version` 入签名：否则攻击者可以保留旧版合法的 url/sha256/签名、只把 version
///   改高，诱使客户端反复"升级"到旧版本（降级攻击）。
///
/// 与 `scripts/update_sign.py` 的 `signed_message` 必须逐字节一致。
fn signed_message(version: &str, sha256: &str) -> String {
    format!(
        "X-Term-update-v1\nversion={}\nsha256={}",
        version.trim(),
        sha256
    )
}

// ===========================================================================
// 按平台选清单
// ===========================================================================

/// 当前平台的更新清单文件名后缀；`None` 表示沿用配置的地址本身。
///
/// 每个平台一份清单文件，而不是把多个平台塞进同一份：
/// - Windows 没有后缀，仍是 `update.json`——已发布的版本都按这个名字取清单，
///   不能改；
/// - macOS 是 `update-darwin-x86_64.json` / `update-darwin-aarch64.json`：两个架构
///   的安装包不同，各自一份。
///
/// 只发了 x86_64 的包时，Apple Silicon 上的应用经 Rosetta 以 x86_64 运行，进程
/// 看到的架构就是 x86_64，自然取到 x86_64 的清单；以后发了 arm64 的包，加上
/// `update-darwin-aarch64.json` 即可，客户端不用改。
pub fn platform_manifest_suffix() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        Some(match std::env::consts::ARCH {
            "aarch64" => "-darwin-aarch64",
            _ => "-darwin-x86_64",
        })
    } else {
        None
    }
}

/// 当前平台实际读取的清单地址：给配置的地址换上平台后缀（见
/// [`platform_manifest_suffix`]）。Windows 原样返回。
pub fn platform_manifest_url(manifest_url: &str) -> AppResult<String> {
    let Some(suffix) = platform_manifest_suffix() else {
        return Ok(manifest_url.to_string());
    };
    manifest_url_with_suffix(&require_https(manifest_url, "更新清单地址")?, suffix)
}

/// 把清单地址的文件名换成带 `suffix` 的那一份：后缀加在扩展名之前，查询串保留。
///
/// `https://host/x-term/update.json` + `-darwin-x86_64` →
/// `https://host/x-term/update-darwin-x86_64.json`
fn manifest_url_with_suffix(url: &reqwest::Url, suffix: &str) -> AppResult<String> {
    let last = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .unwrap_or("");
    // 路径段是百分号编码过的：先解码再拼，push 时会重新编码。
    let last = percent_encoding::percent_decode_str(last)
        .decode_utf8_lossy()
        .into_owned();
    let (stem, ext) = match last.rfind('.') {
        // 点在开头的是 `.well-known` 这类名字的一部分，不是扩展名分隔符。
        Some(i) if i > 0 => (&last[..i], &last[i..]),
        _ => (last.as_str(), ""),
    };
    let mut url = url.clone();
    url.path_segments_mut()
        .map_err(|_| AppError::Update("更新清单地址里没有可替换的文件路径".into()))?
        .pop()
        .push(&format!("{stem}{suffix}{ext}"));
    Ok(url.to_string())
}

/// 规范化清单里的 sha256（去首尾空白、转小写），并要求是 64 位十六进制。
fn normalize_sha256(raw: &str) -> AppResult<String> {
    let digest = raw.trim().to_ascii_lowercase();
    if digest.is_empty() {
        return Err(AppError::Update(
            "更新清单缺少 sha256（必填），已拒绝".into(),
        ));
    }
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AppError::Update(
            "更新清单的 sha256 无效，应为 64 位十六进制".into(),
        ));
    }
    Ok(digest)
}

/// base64 解码为定长字节数组；长度不符或非法 base64 均返回 `None`。
fn decode_fixed<const N: usize>(s: &str) -> Option<[u8; N]> {
    STANDARD.decode(s.trim()).ok()?.try_into().ok()
}

impl UpdateManifest {
    /// 用内置公钥验签。`check` 与 `download` 都要调用：后者的清单由前端回传，不可信。
    fn verify_signature(&self) -> AppResult<()> {
        self.verify_signature_with(UPDATE_PUBKEY)
    }

    fn verify_signature_with(&self, pubkey_b64: &str) -> AppResult<()> {
        let reject = |detail: String| AppError::Update(format!("更新清单验签失败，已拒绝：{}", detail));
        let sha256 = normalize_sha256(&self.sha256)?;
        if self.signature.trim().is_empty() {
            return Err(reject(
                "清单未签名（缺少 signature 字段），请用新版构建脚本重新生成 update.json".into(),
            ));
        }
        let pubkey: [u8; 32] = decode_fixed(pubkey_b64)
            .ok_or_else(|| reject("内置公钥格式错误".into()))?;
        let signature: [u8; 64] = decode_fixed(&self.signature)
            .ok_or_else(|| reject("signature 不是合法的 base64 签名".into()))?;
        VerifyingKey::from_bytes(&pubkey)
            .and_then(|key| {
                key.verify_strict(
                    signed_message(&self.version, &sha256).as_bytes(),
                    &Signature::from_bytes(&signature),
                )
            })
            .map_err(|_| reject("签名与清单内容不匹配".into()))
    }
}

// ===========================================================================
// 下载
// ===========================================================================

/// 从安装包地址推导落地文件名，只保留安全字符（`[A-Za-z0-9._-]`）。
///
/// 文件名来自清单（远端可控），不能直接拼进路径：`..`、路径分隔符、`:`（NTFS 备用
/// 数据流）都可能把文件写到 `updates/` 之外，Windows 保留设备名（CON/NUL…）则会让
/// 创建文件落空。不合规则退回按版本号命名，保证文件名始终是 `updates/` 下的普通名字。
fn installer_file_name(url: &reqwest::Url, version: &str) -> String {
    fn safe(s: &str) -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    }
    fn is_windows_reserved(stem: &str) -> bool {
        let stem = stem.to_ascii_uppercase();
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
            return true;
        }
        ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix)
                .is_some_and(|rest| matches!(rest, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"))
        })
    }

    // 取 path 末段（不含查询串），去掉首尾的 `.`（含 `..`）。
    let last = url
        .path_segments()
        .and_then(|mut segs| segs.next_back())
        .unwrap_or("");
    let name = safe(last).trim_matches('.').to_string();
    let stem = name.split('.').next().unwrap_or("");
    if name.is_empty() || is_windows_reserved(stem) {
        // `safe()` 返回临时 String，先落到局部变量再裁剪（否则借用挂在语句末尾
        // 即释放的临时值上，E0716）。
        let version = safe(version);
        return format!(
            "X-Term_{}_setup.{}",
            version.trim_matches('.'),
            installer_fallback_ext()
        );
    }
    name
}

/// 兜底文件名的扩展名：Windows 的安装器是 exe，macOS 的安装包是磁盘映像 dmg。
fn installer_fallback_ext() -> &'static str {
    if cfg!(target_os = "macos") {
        "dmg"
    } else {
        "exe"
    }
}

/// 流式下载安装包到 `dest_dir`，返回落地文件路径。
///
/// 进度通过 [`events::UPDATE_PROGRESS`] 事件推送（节流后）。下载完成后校验 sha256，
/// 不一致则删除文件并报错；全部通过才登记为待安装（见 [`PENDING_INSTALL`]）。
pub async fn download(
    app: &AppHandle,
    manifest: &UpdateManifest,
    dest_dir: &Path,
) -> AppResult<PathBuf> {
    // 清单由前端回传、不可信：重新验签，并要求安装包地址走 https。
    manifest.verify_signature()?;
    let url = require_https(&manifest.url, "安装包地址")?;
    let expected = normalize_sha256(&manifest.sha256)?;

    tokio::fs::create_dir_all(dest_dir)
        .await
        .map_err(|e| AppError::Update(format!("创建下载目录失败: {}", e)))?;

    let file_name = installer_file_name(&url, &manifest.version);
    let dest = dest_dir.join(&file_name);
    // 临时文件：下载完整 + 校验通过后再原子改名，避免半成品被当作可用安装包。
    // 用追加后缀而不是 with_extension：远端文件名本身以 .part 结尾时两者会撞成同一个路径。
    let tmp = dest_dir.join(format!("{}.part", file_name));

    let resp = DOWNLOAD_HTTP
        .get(url)
        .send()
        .await
        .map_err(|e| AppError::Update(format!("下载安装包失败: {}", e)))?;
    if !resp.status().is_success() {
        return Err(AppError::Update(format!(
            "下载安装包返回状态码 {}",
            resp.status()
        )));
    }

    let total = resp.content_length().unwrap_or(0);
    let mut stream = resp.bytes_stream();

    // 下载 + 校验整体包一层：任何失败路径都清理 .part 残件（网络中断、写盘失败、
    // 校验失败等），避免 updates 目录积累半成品；且只在校验通过后才 rename 成
    // 正式文件，半截安装包永远不会被当作可用包。
    let result: AppResult<()> = async {
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| AppError::Update(format!("创建临时文件失败: {}", e)))?;

        let mut received: u64 = 0;
        let mut last_emitted: u64 = 0;
        let mut hasher = Sha256::new();

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| AppError::Update(format!("下载中断: {}", e)))?;
            received += chunk.len() as u64;
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|e| AppError::Update(format!("写入安装包失败: {}", e)))?;

            // 节流 emit：首次、达到间隔、或结束时推送。
            if received - last_emitted >= PROGRESS_EMIT_INTERVAL {
                last_emitted = received;
                emit_progress(app, received, total);
            }
        }
        file.flush()
            .await
            .map_err(|e| AppError::Update(format!("刷新安装包失败: {}", e)))?;
        drop(file);

        // 收尾：补发 100% 进度。
        emit_progress(app, received, total);

        // 完整性校验：下载字节数与 Content-Length 不符（连接被截断）也视为失败。
        if total > 0 && received != total {
            return Err(AppError::Update(format!(
                "下载不完整：已收到 {} 字节，预期 {} 字节",
                received, total
            )));
        }
        let actual = format!("{:x}", hasher.finalize());
        if !actual.eq_ignore_ascii_case(&expected) {
            return Err(AppError::Update(format!(
                "安装包校验失败：期望 sha256 {}，实际 {}",
                expected, actual
            )));
        }
        Ok(())
    }
    .await;

    if let Err(e) = result {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e);
    }

    // 覆盖旧文件（若存在）后原子改名。
    let _ = tokio::fs::remove_file(&dest).await;
    tokio::fs::rename(&tmp, &dest)
        .await
        .map_err(|e| AppError::Update(format!("保存安装包失败: {}", e)))?;

    // 至此验签、sha256、落地全部通过，登记为待安装；之后只会执行这一个文件。
    *PENDING_INSTALL.lock() = Some(PendingInstall {
        path: dest.clone(),
        dir: dest_dir.to_path_buf(),
        sha256: expected,
    });

    Ok(dest)
}

/// 计算并广播一次下载进度。
fn emit_progress(app: &AppHandle, received: u64, total: u64) {
    let percent = if total > 0 {
        ((received as f64 / total as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8
    } else {
        0
    };
    events::emit(
        app,
        events::UPDATE_PROGRESS,
        UpdateProgressEvent {
            received,
            total,
            percent,
        },
    );
}

// ===========================================================================
// 安装
// ===========================================================================

/// 待安装的安装包：仅由 [`download`] 在验签与 sha256 校验全部通过后登记。
#[derive(Debug, Clone)]
struct PendingInstall {
    /// 落地文件路径（位于 `dir` 之下）。
    path: PathBuf,
    /// 落地目录（数据目录下的 updates/），安装时用来约束路径。
    dir: PathBuf,
    /// 清单里经签名背书的 sha256，安装前据此复验。
    sha256: String,
}

/// 最近一次下载并通过校验的安装包。安装只认这里登记的路径——前端不传路径，
/// 也就不存在"让应用执行任意可执行文件"的入口。
static PENDING_INSTALL: parking_lot::Mutex<Option<PendingInstall>> = parking_lot::const_mutex(None);

/// 流式计算文件 sha256（小写十六进制）。
fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// 安装前复验落地文件：仍在 `dir` 内、是普通文件、sha256 与签名清单一致。
///
/// 路径比较用 canonicalize 之后的真实路径，`updates/` 里的符号链接 / 目录联接指向
/// 目录之外时同样会被拒绝。
fn verified_installer(pending: &PendingInstall) -> AppResult<PathBuf> {
    let reject = |detail: String| AppError::Update(format!("安装包复验未通过，请重新下载：{}", detail));
    let (Ok(dir), Ok(real_path)) = (
        pending.dir.canonicalize(),
        pending.path.canonicalize(),
    ) else {
        return Err(reject("更新目录或安装包不存在".into()));
    };
    if !real_path.starts_with(&dir) {
        return Err(reject("安装包不在更新目录内".into()));
    }
    if !real_path.is_file() {
        return Err(reject("安装包不是普通文件".into()));
    }
    let actual = sha256_file(&real_path).map_err(|e| reject(format!("读取失败: {}", e)))?;
    if !actual.eq_ignore_ascii_case(&pending.sha256) {
        return Err(reject("文件已被修改或损坏".into()));
    }
    Ok(pending.path.clone())
}

/// 拉起安装器并退出当前进程。
///
/// 只安装后端登记的那个安装包（见 [`PENDING_INSTALL`]），不接收任何来自前端的路径。
///
/// Windows 下直接 `spawn` 安装器进程（不经 `cmd /C start`——cmd 会对路径做
/// 二次解析，路径含 `&` 等字符时会被当成多条命令执行，存在命令注入面；且
/// 含空格的路径会被截断导致启动失败）。spawn 出的进程独立于本应用，父进程
/// 退出后安装器继续运行，由 NSIS 安装器接管覆盖升级。
pub fn install_and_exit(app: &AppHandle) -> AppResult<()> {
    // 取走即清空：无论本次成败，都必须重新下载才能再次安装，失败后不复用可疑文件。
    let Some(pending) = PENDING_INSTALL.lock().take() else {
        return Err(AppError::Update(
            "没有已校验的安装包，请先重新下载".into(),
        ));
    };
    let installer = verified_installer(&pending)?;
    // macOS 的安装包是磁盘映像（.dmg），不能当程序运行：这一步还没有实现自动
    // 替换应用，明确告诉用户怎么办，而不是抛一句系统的"权限不足"。
    #[cfg(target_os = "macos")]
    {
        return Err(AppError::Update(format!(
            "macOS 暂不支持一键安装：请打开 `{}` 手动安装（安装包已下载并校验通过）",
            installer.display()
        )));
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::process::Command::new(installer)
            .spawn()
            .map_err(|e| AppError::Update(format!("启动安装器失败: {}", e)))?;

        // 触发 Tauri 正常退出流程（含清理），由安装器接管升级。
        app.exit(0);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::Signer;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// 测试专用密钥（与内置公钥无关）及其 base64 公钥。
    fn test_key() -> (ed25519_dalek::SigningKey, String) {
        let signing = ed25519_dalek::SigningKey::from_bytes(&[0x42; 32]);
        let pubkey = STANDARD.encode(signing.verifying_key().to_bytes());
        (signing, pubkey)
    }

    /// 按 [`signed_message`] 的同一套规则给清单签名。
    fn signed(
        signing: &ed25519_dalek::SigningKey,
        version: &str,
        sha256: &str,
    ) -> UpdateManifest {
        let signature = signing.sign(signed_message(version, &normalize_sha256(sha256).unwrap()).as_bytes());
        UpdateManifest {
            version: version.into(),
            notes: String::new(),
            url: "https://example.com/x-term/X-Term_0.2.0_x64-setup.exe".into(),
            sha256: sha256.into(),
            signature: STANDARD.encode(signature.to_bytes()),
        }
    }

    #[test]
    fn version_compare() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(is_newer("v0.2.0", "0.1.0")); // 容忍 v 前缀
        assert!(!is_newer("0.1.0", "0.1.0")); // 相等
        assert!(!is_newer("0.1.0", "0.2.0")); // 降级
        assert!(!is_newer("0.1", "0.1.0")); // 段数不足按 0
    }

    // --- 签名 ---

    #[test]
    fn signature_accepts_signed_manifest() {
        let (signing, pubkey) = test_key();
        assert!(signed(&signing, "0.2.0", SHA)
            .verify_signature_with(&pubkey)
            .is_ok());
    }

    /// sha256 大小写、首尾空白在验签前会被规范化，不应导致误拒。
    #[test]
    fn signature_normalizes_sha256() {
        let (signing, pubkey) = test_key();
        let m = signed(&signing, "0.2.0", &format!("  {}  ", SHA.to_ascii_uppercase()));
        assert!(m.verify_signature_with(&pubkey).is_ok());
    }

    #[test]
    fn signature_rejects_tampered_version_or_sha256() {
        let (signing, pubkey) = test_key();
        let mut m = signed(&signing, "0.2.0", SHA);
        m.version = "0.3.0".into(); // 只改版本号：伪造 / 降级场景
        assert!(m.verify_signature_with(&pubkey).is_err());
        m = signed(&signing, "0.2.0", SHA);
        m.sha256 = "f".repeat(64); // 换包
        assert!(m.verify_signature_with(&pubkey).is_err());
    }

    #[test]
    fn signature_rejects_unsigned_manifest() {
        let (signing, pubkey) = test_key();
        let mut m = signed(&signing, "0.2.0", SHA);
        m.signature.clear();
        assert!(m.verify_signature_with(&pubkey).is_err());
        m = signed(&signing, "0.2.0", SHA);
        m.signature = "not-base64!!".into();
        assert!(m.verify_signature_with(&pubkey).is_err());
        m = signed(&signing, "0.2.0", SHA);
        m.sha256.clear();
        assert!(m.verify_signature_with(&pubkey).is_err());
    }

    #[test]
    fn signature_rejects_other_key() {
        let (signing, pubkey) = test_key();
        // 测试密钥签的清单，内置公钥必须拒绝。
        assert!(signed(&signing, "0.2.0", SHA).verify_signature().is_err());
        // 另一把密钥签的清单，测试公钥必须拒绝。
        let other = ed25519_dalek::SigningKey::from_bytes(&[0x24; 32]);
        assert!(signed(&other, "0.2.0", SHA)
            .verify_signature_with(&pubkey)
            .is_err());
    }

    /// 由发布签名脚本（scripts/update_sign.py，cryptography 库）产出的向量：
    /// 锁定两端的消息格式逐字节一致，且内置公钥确实是发布私钥对应的公钥。
    #[test]
    fn signature_accepts_release_tool_vectors() {
        let vector = UpdateManifest {
            version: "0.9.9".into(),
            notes: String::new(),
            url: "https://example.com/x-term/X-Term_0.9.9_x64-setup.exe".into(),
            sha256: SHA.into(),
            signature: "G+uvMX3JRCUjC4Q1etJoTfUWBzyehTQPjCGHFrxtbPGGA2EjQfS+318B3izL1Itl/wXmSRIZAioOqSGn5bGeDQ==".into(),
        };
        // 固定种子（00..1f）测试密钥的公钥。
        vector
            .verify_signature_with("A6EHv/POEL4dcN0Y50vAmWfk1jCbpQ1fHdyGZBJVMbg=")
            .expect("Python 测试密钥签名应通过 Rust 验签");

        let release = UpdateManifest {
            signature: "6L15ayQs6DJfo8FvpB0uxp5K6SwdMmLe1RdPTqkvGj+Mxn6sYKY6kR/PPNZY/rDdcC9IbsphqqCCu92Y2o1wAA==".into(),
            ..vector
        };
        release
            .verify_signature()
            .expect("发布私钥的签名应通过内置公钥验签");
    }

    #[test]
    fn embedded_pubkey_is_well_formed() {
        let decoded = decode_fixed::<32>(UPDATE_PUBKEY).expect("UPDATE_PUBKEY 应为 32 字节公钥的 base64");
        assert!(VerifyingKey::from_bytes(&decoded).is_ok());
    }

    /// 旧格式清单（缺字段 / 显式 null）能解析，但会因未签名在验签时被拒。
    #[test]
    fn manifest_tolerates_null_and_missing_optional_fields() {
        let m: UpdateManifest =
            serde_json::from_str(r#"{"version":"1.0.0","url":"https://h/a.exe"}"#).unwrap();
        assert!(m.notes.is_empty() && m.sha256.is_empty() && m.signature.is_empty());
        assert!(m.verify_signature().is_err());

        let m: UpdateManifest = serde_json::from_str(
            r#"{"version":"1.0.0","notes":"n","url":"https://h/a.exe","sha256":null}"#,
        )
        .unwrap();
        assert!(m.sha256.is_empty());
    }

    // --- 地址 ---

    #[test]
    fn https_required() {
        let ok = require_https("https://example.com/x-term/update.json", "更新清单地址").unwrap();
        assert_eq!(ok.as_str(), "https://example.com/x-term/update.json");
        assert!(require_https("  HTTPS://example.com  ", "地址").is_ok());
        for bad in [
            "http://example.com/update.json",
            "ftp://example.com/a.exe",
            "file:///C:/Windows/System32/cmd.exe",
            "update.json",
            "",
        ] {
            assert!(require_https(bad, "地址").is_err(), "{} 应被拒绝", bad);
        }
    }

    /// 安全的落地文件名：不含路径分隔符 / 盘符 / 控制字符，不以 `.` 开头（排除
    /// `..` 这类相对路径片段）。
    fn safe_file_name(name: &str) -> bool {
        !name.is_empty()
            && !name.starts_with('.')
            && !name.contains(['/', '\\', ':'])
            && name.chars().all(|c| !c.is_control())
    }

    #[test]
    fn file_name_sanitized() {
        let name = |url: &str| {
            installer_file_name(&reqwest::Url::parse(url).unwrap(), "0.2.0")
        };
        assert_eq!(name("https://h/x-term/X-Term_0.2.0_x64-setup.exe"), "X-Term_0.2.0_x64-setup.exe");
        // 查询串不进文件名
        assert_eq!(name("https://h/x-term/setup.exe?download=1&next=/y"), "setup.exe");
        // 反斜杠：url 解析时按路径分隔符处理，`..` 段被消解
        assert_eq!(name("https://h/a/..\\..\\evil.exe"), "evil.exe");
        // 百分号编码的分隔符 / 盘符 / NTFS 备用数据流 → 下划线，首尾的 `.` 被去掉。
        // `url` 2.5.x 不会把路径里的 `%5C` 解码成分隔符，它会原样保留、再由 safe()
        // 把 `%` 换成下划线。这里只断言"结果是个安全的普通文件名"，不绑死某一种
        // 编码形态：换一个会解码的 url 版本，断言照样成立。
        let encoded = name("https://h/a/..%5C..%5Cevil.exe");
        assert_eq!(encoded, "_5C.._5Cevil.exe");
        assert!(safe_file_name(&encoded), "{} 不是安全文件名", encoded);
        assert_eq!(name("https://h/a/C:evil.exe"), "C_evil.exe");
        assert_eq!(name("https://h/a/setup.exe:stream"), "setup.exe_stream");
        // Windows 保留设备名、空末段、纯点 → 退回按版本号命名
        for bad in ["https://h/a/NUL.exe", "https://h/a/con", "https://h/a/com1.txt.exe", "https://h/a/", "https://h/a/.."] {
            let expected = format!("X-Term_0.2.0_setup.{}", installer_fallback_ext());
            assert_eq!(name(bad), expected, "{}", bad);
        }
        // 仅保留设备名前缀的普通名字不受影响
        assert_eq!(name("https://h/a/console.exe"), "console.exe");
        // 非 ASCII 字符逐个替换为下划线。路径段保持百分号编码（`url` 2.5.x 不解码），
        // 所以被替换的是 `%E5` 这样的编码字节；换一个会解码的 url 版本，结果就是
        // 每个汉字一个下划线。两种都是安全文件名，断言不绑死具体形态。
        let non_ascii = name("https://h/a/安装包.exe");
        assert!(safe_file_name(&non_ascii), "{} 不是安全文件名", non_ascii);
        assert!(non_ascii.is_ascii() && non_ascii.ends_with(".exe"));
        // 退回命名时版本号同样过滤
        assert_eq!(
            installer_file_name(&reqwest::Url::parse("https://h/a/").unwrap(), "0.2.0 beta"),
            format!("X-Term_0.2.0_beta_setup.{}", installer_fallback_ext())
        );
    }

    /// 按平台选清单：后缀加在扩展名之前，查询串保留；路径里的百分号编码原样往返。
    #[test]
    fn platform_manifest_url_inserts_suffix_before_extension() {
        let rewrite = |url: &str, suffix: &str| {
            manifest_url_with_suffix(&reqwest::Url::parse(url).unwrap(), suffix).unwrap()
        };
        assert_eq!(
            rewrite("https://h/x-term/update.json", "-darwin-x86_64"),
            "https://h/x-term/update-darwin-x86_64.json"
        );
        assert_eq!(
            rewrite("https://h/x-term/update.json", "-darwin-aarch64"),
            "https://h/x-term/update-darwin-aarch64.json"
        );
        // 自定义的清单名与查询串。
        assert_eq!(
            rewrite("https://h/x-term/my-list.json?v=2", "-darwin-x86_64"),
            "https://h/x-term/my-list-darwin-x86_64.json?v=2"
        );
        // 没有扩展名：后缀直接接在名字后面。
        assert_eq!(
            rewrite("https://h/x-term/manifest", "-darwin-x86_64"),
            "https://h/x-term/manifest-darwin-x86_64"
        );
        // 以点开头的名字：点不算扩展名分隔符。
        assert_eq!(
            rewrite("https://h/x-term/.hidden", "-darwin-x86_64"),
            "https://h/x-term/.hidden-darwin-x86_64"
        );
        // 非 ASCII 文件名：解码后再拼，不会把 `%` 二次编码。
        assert_eq!(
            rewrite("https://h/x-term/%E6%B8%85%E5%8D%95.json", "-darwin-x86_64"),
            "https://h/x-term/%E6%B8%85%E5%8D%95-darwin-x86_64.json"
        );
    }

    /// 当前平台的后缀与"把后缀接上去"的规则要一致，否则 Windows 上会误读别的清单。
    #[test]
    fn platform_suffix_matches_naming_rule() {
        match platform_manifest_suffix() {
            // Windows（及其它平台）：沿用 update.json，已发布的版本都按这个名字取。
            None => assert_eq!(
                platform_manifest_url("https://h/x-term/update.json").unwrap(),
                "https://h/x-term/update.json"
            ),
            // macOS：只认 darwin-x86_64 / darwin-aarch64 两个名字。
            Some(suffix @ ("-darwin-x86_64" | "-darwin-aarch64")) => assert_eq!(
                platform_manifest_url("https://h/x-term/update.json").unwrap(),
                format!("https://h/x-term/update{suffix}.json")
            ),
            Some(other) => panic!("未知的平台后缀: {other}"),
        }
    }

    // --- 安装复验 ---

    /// 在系统临时目录下建一个独立的 `updates/`，里面放一个"安装包"。
    fn fixture(tag: &str, contents: &[u8]) -> PendingInstall {
        let dir = std::env::temp_dir().join(format!("x-term-updater-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("X-Term_0.2.0_x64-setup.exe");
        std::fs::write(&path, contents).unwrap();
        PendingInstall {
            sha256: sha256_file(&path).unwrap(),
            path,
            dir,
        }
    }

    fn cleanup(pending: &PendingInstall) {
        let _ = std::fs::remove_dir_all(&pending.dir);
    }

    #[test]
    fn sha256_file_known_vector() {
        let pending = fixture("hash", b"abc");
        assert_eq!(
            pending.sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        cleanup(&pending);
    }

    #[test]
    fn installer_accepted_when_untouched() {
        let pending = fixture("ok", b"installer-bytes");
        assert_eq!(verified_installer(&pending).unwrap(), pending.path);
        cleanup(&pending);
    }

    #[test]
    fn installer_rejected_when_modified() {
        let pending = fixture("modified", b"installer-bytes");
        // 下载后、安装前被替换成别的内容
        std::fs::write(&pending.path, b"tampered").unwrap();
        assert!(verified_installer(&pending).is_err());
        cleanup(&pending);
    }

    #[test]
    fn installer_rejected_outside_updates_dir() {
        let pending = fixture("outside", b"installer-bytes");
        // 内容与哈希都完全正确，但文件不在 updates/ 下（例如系统目录里的任意程序）。
        let outside = std::env::temp_dir().join(format!("x-term-updater-test-{}-outside.exe", std::process::id()));
        std::fs::copy(&pending.path, &outside).unwrap();
        let stray = PendingInstall {
            path: outside.clone(),
            ..pending.clone()
        };
        assert!(verified_installer(&stray).is_err());
        let _ = std::fs::remove_file(&outside);
        cleanup(&pending);
    }

    #[test]
    fn installer_rejected_when_missing_or_not_file() {
        let pending = fixture("missing", b"installer-bytes");
        std::fs::remove_file(&pending.path).unwrap();
        assert!(verified_installer(&pending).is_err());
        // 同名目录顶替安装包
        std::fs::create_dir(&pending.path).unwrap();
        assert!(verified_installer(&pending).is_err());
        cleanup(&pending);
    }
}
