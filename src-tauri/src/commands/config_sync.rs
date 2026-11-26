//! Git 配置同步。
//!
//! 四个命令：
//! - [`config_sync_load`]：读取同步配置与状态（不含机密明文）；
//! - [`config_sync_save`]：保存仓库配置与机密（访问令牌 / 同步口令）；
//! - [`config_sync_run`]：执行一次同步（拉取 → 合并 → 提交 → 推送；`dry_run` 仅检查）；
//! - [`config_sync_disconnect`]：删除本地克隆与机密。
//!
//! 设计要点：
//! - 仓库里**只有一个文件** `config.xtermbackup`：与加密备份同格式（Argon2id +
//!   AES-256-GCM，随机 salt / nonce），密钥由用户设置的**同步口令**派生。会话、
//!   凭据、TOTP、AI 密钥等全部在密文里，仓库不落任何明文。代价是 git 历史看不到
//!   字段级 diff，换来的是把配置放进任何托管平台都安全。
//! - 机密（访问令牌、同步口令）用本机保险库加密后存于
//!   `<数据目录>/config-sync/secrets.json`——**不随配置同步**，换机后需重新输入。
//!   因此同步要求保险库已解锁。
//! - git 操作调用本机 `git` 命令行（不引入 git 库）。令牌只经 `http.extraHeader`
//!   传给 git 进程，不写进 `.git/config`，也不出现在仓库地址里。
//! - 合并语义：会话 / 凭据 / 连接等记录**按 id upsert**（删除不传播）；
//!   应用设置与 MCP 配置整份以**远端为准**（本机专属的键除外，见 [`LOCAL_PATHS`]），
//!   随后本机数据重新导出并推送——两台设备都改过时，记录是并集，设置是
//!   "后同步的覆盖先同步的"。
//! - 本地克隆 `<数据目录>/config-sync/repo` 只是数据库的派生物：每次同步先对齐
//!   远端，提交冲突 / 分叉一律以远端为底重新生成，不需要用户处理。

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::map::Entry;
use serde_json::{json, Value};
use tauri::{Manager, State};

use crate::backup::{decrypt_payload, encrypt_payload, BackupCounts, BackupPayload};
use crate::config::{settings_load_from_disk, ConfigSyncSettings, Settings};
use crate::error::{AppError, AppResult};
use crate::state::AppState;
use crate::storage::json_store;
use crate::storage::secure::CredentialVault;

use super::backup::{
    apply_payload_whole, collect_payload, read_json_value, vault_for_payload,
};

/// 仓库中的配置文件名（加密备份格式）。
const CONFIG_FILENAME: &str = "config.xtermbackup";
/// 同步工作目录（位于应用数据目录下）：`secrets.json` / `state.json` / `repo/`。
const SYNC_DIR: &str = "config-sync";
const SECRETS_FILENAME: &str = "secrets.json";
const STATE_FILENAME: &str = "state.json";

/// 单条 git 命令的最长等待时间（对端不应答时 git 自身的超时可长达数分钟）。
const GIT_TIMEOUT: Duration = Duration::from_secs(180);

/// 不参与同步的应用设置键（JSON 路径）：每台机器各不相同，同步过去只会互相覆盖。
const LOCAL_PATHS: &[&[&str]] = &[
    &["sidebarWidth"],
    &["sidebarCollapsed"],
    &["recentSessionIds"],
    &["firstRun"],
    &["terminal", "downloadDir"],
    &["terminal", "localShell"],
    &["ai", "fileAccess", "workspaceDirs"],
    &["ai", "localSkillsDir"],
    &["configSync", "gitName"],
    &["configSync", "gitEmail"],
    &["configSync", "deviceName"],
];

/// 同步互斥锁：同一进程同时只允许一次同步（手动 + 定时可能撞车）。
static SYNC_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

// ===========================================================================
// 配置 / 机密 / 状态的读写
// ===========================================================================

/// 机密文件里的两项（此处是**密文**，`load_secrets` 才解密）。
#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase", default)]
struct Secrets {
    token: Option<String>,
    passphrase: Option<String>,
}

/// 同步状态（上次同步到的远端提交，用于判断远端是否有本机没见过的配置）。
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SyncState {
    last_commit: Option<String>,
    last_sync_at: Option<String>,
}

/// 返回给前端的同步配置视图（不含机密明文，只报告是否已设置）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigSyncView {
    pub config: ConfigSyncSettings,
    pub has_token: bool,
    pub has_passphrase: bool,
    pub last_sync_at: Option<String>,
}

/// 一次同步的结果摘要。`dry_run` 时 `pulled` / `pushed` 表示"将会"。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub dry_run: bool,
    /// 远端分支上是否已有配置文件。
    pub remote_exists: bool,
    /// 远端有本机没见过的配置，已（将）合并进本机。
    pub pulled: bool,
    /// 本机配置相对远端有变化，已（将）提交并推送。
    pub pushed: bool,
    /// 本次涉及的数据条目数。
    pub counts: BackupCounts,
    /// 远端配置最后由哪台设备同步。
    pub remote_device: Option<String>,
    /// 远端配置最后同步时间（RFC3339）。
    pub remote_time: Option<String>,
}

fn sync_dir(state: &AppState) -> PathBuf {
    state.data_dir.join(SYNC_DIR)
}

/// 读取机密文件里的密文（不解密）。不存在返回全空。
fn read_secrets_encrypted(state: &AppState) -> AppResult<Secrets> {
    let encrypted: Option<Value> = read_json_value(&sync_dir(state).join(SECRETS_FILENAME))?;
    let Some(encrypted) = encrypted else {
        return Ok(Secrets::default());
    };
    let str_at = |key: &str| {
        encrypted
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    Ok(Secrets {
        token: str_at("token"),
        passphrase: str_at("passphrase"),
    })
}

/// 取出已解锁的保险库。
fn vault_unlocked(state: &AppState) -> AppResult<CredentialVault> {
    let guard = state.vault_read()?;
    guard.as_ref().cloned().ok_or_else(|| {
        AppError::Auth("请先创建或解锁凭据保险库（同步口令与访问令牌由保险库加密保存）".into())
    })
}

/// 读取并解密机密。文件不存在返回全空；存在则要求保险库已解锁。
fn load_secrets(state: &AppState) -> AppResult<Secrets> {
    let encrypted = read_secrets_encrypted(state)?;
    if encrypted.token.is_none() && encrypted.passphrase.is_none() {
        return Ok(Secrets::default());
    }
    let vault = vault_unlocked(state)?;
    let decrypt = |enc: &Option<String>| -> AppResult<Option<String>> {
        match enc {
            None => Ok(None),
            Some(enc) => {
                let blob = CredentialVault::decode_blob(enc)?;
                Ok(Some(vault.decrypt_str(&blob)?))
            }
        }
    };
    Ok(Secrets {
        token: decrypt(&encrypted.token)?,
        passphrase: decrypt(&encrypted.passphrase)?,
    })
}

/// 读取同步状态（不存在 / 损坏按从未同步处理）。
fn read_sync_state(state: &AppState) -> SyncState {
    json_store::read_json(&sync_dir(state).join(STATE_FILENAME)).unwrap_or_default()
}

/// 校验并规整同步配置，返回 (仓库地址, 分支)。
///
/// 两者会作为独立参数传给 git 进程：这里挡掉以 `-` 开头、含空白 / 控制字符的值，
/// 防止被当成 git 选项。
fn validate_config(cfg: &ConfigSyncSettings) -> AppResult<(String, String)> {
    let url = cfg.repo_url.trim();
    if url.is_empty() {
        return Err(AppError::InvalidInput("请先填写 Git 仓库地址".into()));
    }
    if url.starts_with('-') || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(AppError::InvalidInput("Git 仓库地址不合法".into()));
    }
    let remote = ["https://", "http://", "ssh://", "git://", "git@"]
        .iter()
        .any(|p| url.starts_with(p));
    // 也接受本地裸仓库 / 目录（绝对路径），便于内网共享目录或自建仓库。
    let bytes = url.as_bytes();
    let local = url.starts_with('/') || (bytes.len() >= 3 && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/'));
    if !remote && !local {
        return Err(AppError::InvalidInput(
            "Git 仓库地址不合法：仅支持 https:// 、ssh:// 、git@ 形式或本地绝对路径".into(),
        ));
    }

    let branch = if cfg.branch.trim().is_empty() {
        "main".to_string()
    } else {
        cfg.branch.trim().to_string()
    };
    let branch_ok = !branch.starts_with(['-', '.'])
        && !branch.contains("..")
        && !branch.ends_with('/')
        && !branch.ends_with(".lock")
        && branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'));
    if !branch_ok || branch.len() > 200 {
        return Err(AppError::InvalidInput("分支名不合法".into()));
    }

    if !matches!(cfg.auth_type.as_str(), "token" | "none") {
        return Err(AppError::InvalidInput("鉴权方式不合法".into()));
    }
    for (label, value) in [
        ("提交者名称", &cfg.git_name),
        ("提交者邮箱", &cfg.git_email),
        ("设备名称", &cfg.device_name),
    ] {
        if value.chars().any(char::is_control) {
            return Err(AppError::InvalidInput(format!("{}含有不允许的字符", label)));
        }
    }
    if !cfg.git_email.trim().is_empty() && !cfg.git_email.contains('@') {
        return Err(AppError::InvalidInput("提交者邮箱格式不正确".into()));
    }
    Ok((url.to_string(), branch))
}

/// 默认设备名：主机名（提交信息里用来分辨设备）。
fn default_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "X-Term".into())
}

fn build_view(state: &AppState) -> AppResult<ConfigSyncView> {
    let secrets = read_secrets_encrypted(state)?;
    Ok(ConfigSyncView {
        config: settings_load_from_disk(state)?.config_sync,
        has_token: secrets.token.is_some(),
        has_passphrase: secrets.passphrase.is_some(),
        last_sync_at: read_sync_state(state).last_sync_at,
    })
}

// ===========================================================================
// 设置中本机专属键的处理
// ===========================================================================

/// 剔除本机专属键后的设置（用于写入仓库）。
fn sanitized_settings(settings: &Settings) -> Value {
    let mut v = serde_json::to_value(settings).unwrap_or_else(|_| json!({}));
    for path in LOCAL_PATHS {
        let (key, parents) = path.split_last().expect("路径非空");
        let pointer = format!("/{}", parents.join("/"));
        let parent = if parents.is_empty() { Some(&mut v) } else { v.pointer_mut(&pointer) };
        if let Some(parent) = parent.and_then(Value::as_object_mut) {
            parent.remove(*key);
        }
    }
    v
}

/// 把 `local`（本机当前设置）里的本机专属键回填进即将落盘的 `settings`。
///
/// 远端设置不携带这些键（见 [`sanitized_settings`]），导入时必须用本机现值补回，
/// 否则侧栏宽度、下载目录、设备名等会被重置成默认值。本机没有该键时保持不动。
fn restore_local_keys(settings: &mut Value, local: &Value) {
    for path in LOCAL_PATHS {
        let Some(value) = local.pointer(&format!("/{}", path.join("/"))) else {
            continue;
        };
        let _ = set_path(settings, path, value);
    }
}

/// 把 `value` 写到 `dst` 的 `path` 上（缺中间对象时补空对象）。
/// `dst` 或途经的中间值不是对象时返回 false（结构异常，放弃该键）。
fn set_path(dst: &mut Value, path: &[&str], value: &Value) -> bool {
    let Some((key, rest)) = path.split_first() else {
        return true;
    };
    let Value::Object(obj) = dst else {
        return false;
    };
    if rest.is_empty() {
        obj.insert((*key).to_string(), value.clone());
        return true;
    }
    match obj.entry((*key).to_string()) {
        Entry::Occupied(e) => set_path(e.into_mut(), rest, value),
        Entry::Vacant(v) => set_path(v.insert(json!({})), rest, value),
    }
}

/// 两个载荷的规范 JSON 是否一致（判定"本机相对远端有没有变化"）。
///
/// 比较解密后的载荷而不是密文文件：加密每次都用新的 salt / nonce，密文永远不同。
fn same_payload(a: &BackupPayload, b: &BackupPayload) -> bool {
    match (serde_json::to_string(a), serde_json::to_string(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

// ===========================================================================
// git 调用
// ===========================================================================

fn git_not_found() -> AppError {
    AppError::Config("未找到 git 命令，请先安装 Git 并确保其在 PATH 中".into())
}

/// 定位本机 `git` 可执行文件（首次成功后缓存）。
fn find_git() -> AppResult<PathBuf> {
    static GIT: OnceLock<Option<PathBuf>> = OnceLock::new();
    if let Some(found) = GIT.get() {
        return found.clone().ok_or_else(git_not_found);
    }
    let mut candidates: Vec<PathBuf> = vec![PathBuf::from("git")];
    if cfg!(windows) {
        for base in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
            if let Some(dir) = std::env::var_os(base) {
                candidates.push(PathBuf::from(&dir).join("Git").join("cmd").join("git.exe"));
            }
        }
    }
    for candidate in candidates {
        let ok = Command::new(&candidate)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            let _ = GIT.set(Some(candidate.clone()));
            return Ok(candidate);
        }
    }
    Err(git_not_found())
}

/// 不弹出控制台窗口（发布态是 GUI 子系统，否则每条 git 命令都会闪一下黑框）。
fn no_console(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
}

enum GitOutput {
    Success(String),
    Failure(String),
}

/// 带鉴权与身份配置的 git 调用器。
struct Git {
    git: PathBuf,
    /// 本地克隆目录。
    dir: PathBuf,
    /// HTTPS 访问令牌（None = 不加鉴权头：SSH / 本地 / 公开仓库）。
    token: Option<String>,
    git_name: String,
    git_email: String,
}

impl Git {
    fn new(git: PathBuf, dir: PathBuf, token: Option<String>, git_name: String, git_email: String) -> Self {
        Self {
            git,
            dir,
            token,
            git_name: git_name.trim().is_empty().then(|| "X-Term".into()).unwrap_or(git_name),
            git_email: git_email
                .trim()
                .is_empty()
                .then(|| "x-term@localhost".into())
                .unwrap_or(git_email),
        }
    }

    fn command(&self) -> Command {
        let mut c = Command::new(&self.git);
        let mut args: Vec<String> = vec![
            "-C".into(),
            self.dir.to_string_lossy().into_owned(),
            // 清空凭据助手 + 禁止终端询问：避免 git 弹出账号密码提示把后台任务卡死。
            "-c".into(),
            "credential.helper=".into(),
            // 仓库里只有我们自己写的文本文件，关掉换行转换保证字节稳定。
            "-c".into(),
            "core.autocrlf=false".into(),
            "-c".into(),
            format!("user.name={}", self.git_name),
            "-c".into(),
            format!("user.email={}", self.git_email),
        ];
        if let Some(token) = &self.token {
            let basic = base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));
            args.push("-c".into());
            args.push(format!("http.extraHeader=Authorization: Basic {basic}"));
        }
        no_console(&mut c);
        c.args(&args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_ASKPASS")
            .env_remove("SSH_ASKPASS")
            .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    /// 执行 git 命令，带看门狗超时。
    fn spawn(&self, args: &[&str]) -> AppResult<GitOutput> {
        let mut child = self
            .command()
            .args(args)
            .spawn()
            .map_err(|e| AppError::Config(format!("启动 git 失败: {}", e)))?;
        // 并发抽干 stdout / stderr：管道写满而没人读时 git 会一直阻塞在写上。
        let drain = |pipe: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut pipe) = pipe {
                    let _ = pipe.read_to_end(&mut buf);
                }
                String::from_utf8_lossy(&buf).into_owned()
            })
        };
        let mut out_handles = Vec::new();
        let stdout = child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>);
        let stderr = child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>);
        for pipe in [stdout, stderr].into_iter().flatten() {
            out_handles.push(drain(Some(pipe)));
        }

        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    // 卡在网络上（对端不应答）时不能无限期占住阻塞线程。
                    if started.elapsed() > GIT_TIMEOUT {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(AppError::Config(format!(
                            "git {} 超时（{} 秒无响应）",
                            args.join(" "),
                            GIT_TIMEOUT.as_secs()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => return Err(AppError::Config(format!("等待 git 进程失败: {}", e))),
            }
        };
        let mut outputs = Vec::new();
        for h in out_handles {
            outputs.push(h.join().unwrap_or_default());
        }
        Ok(if status.success() {
            GitOutput::Success(outputs.first().cloned().unwrap_or_default())
        } else {
            GitOutput::Failure(outputs.get(1).or_else(|| outputs.first()).cloned().unwrap_or_default())
        })
    }

    /// 执行 git 命令，成功返回 stdout（已去首尾空白），失败返回带 stderr 的错误。
    fn run(&self, args: &[&str]) -> AppResult<String> {
        match self.spawn(args)? {
            GitOutput::Success(stdout) => Ok(stdout.trim().to_string()),
            GitOutput::Failure(stderr) => Err(AppError::Config(format!(
                "git {} 失败: {}",
                args.join(" "),
                snippet(&stderr)
            ))),
        }
    }

    /// 执行 git 命令；非零退出码返回 None（用于"引用是否存在"这类探测）。
    fn try_run(&self, args: &[&str]) -> AppResult<Option<String>> {
        match self.spawn(args)? {
            GitOutput::Success(s) => Ok(Some(s.trim().to_string())),
            GitOutput::Failure(_) => Ok(None),
        }
    }
}

/// 截取 stderr 用于报错（限长，去掉尾部空白行）。
fn snippet(s: &str) -> String {
    let s = s.trim();
    if s.len() <= 600 {
        s.to_string()
    } else {
        let mut end = 600;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    }
}

/// 建立本地克隆（不存在时）：`git init` + 关联远端，并保证远端地址与配置一致。
///
/// 分支设置变更后，旧克隆停在原分支上——本地克隆只是派生物，直接删掉重建。
fn ensure_repo(git: &Git, url: &str, branch: &str) -> AppResult<()> {
    let exists = git.dir.join(".git").exists();
    let mut fresh = !exists;
    if exists {
        let current = git.try_run(&["symbolic-ref", "--short", "HEAD"])?;
        if current.as_deref() != Some(branch) {
            std::fs::remove_dir_all(&git.dir)?;
            fresh = true;
        }
    }
    if fresh {
        // `git -C <dir>` 要求目录已存在。
        std::fs::create_dir_all(&git.dir)?;
        if git.run(&["init", "-b", branch]).is_err() {
            // git < 2.28 不支持 `init -b`。
            git.run(&["init"])?;
            git.run(&["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")])?;
        }
    }
    let origin = git.try_run(&["remote", "get-url", "origin"])?;
    match origin {
        Some(cur) if cur == url => Ok(()),
        Some(_) => git.run(&["remote", "set-url", "origin", url]).map(|_| ()),
        None => git.run(&["remote", "add", "origin", url]).map(|_| ()),
    }
}

// ===========================================================================
// 同步主体
// ===========================================================================

/// 同步的执行主体（阻塞线程池内运行）。
fn sync_inner(state: &AppState, dry_run: bool) -> AppResult<SyncReport> {
    let cfg = settings_load_from_disk(state)?.config_sync;
    let (url, branch) = validate_config(&cfg)?;
    let secrets = load_secrets(state)?;
    let token = if cfg.auth_type == "token" { secrets.token } else { None };
    let passphrase = secrets
        .passphrase
        .filter(|p| !p.is_empty())
        .ok_or_else(|| AppError::InvalidInput("请先设置同步口令（用于加解密仓库中的配置）".into()))?;
    if !state.vault_ready() {
        return Err(AppError::Auth("请先解锁凭据保险库后再同步".into()));
    }

    let git = Git::new(
        find_git()?,
        sync_dir(state).join("repo"),
        token,
        cfg.git_name.clone(),
        cfg.git_email.clone(),
    );
    ensure_repo(&git, &url, &branch)?;
    git.run(&["fetch", "--prune", "origin"])?;

    let remote_ref = format!("refs/remotes/origin/{branch}");
    let remote_hash = git.try_run(&["rev-parse", "--verify", "--quiet", &remote_ref])?;
    let (mut remote_device, mut remote_time) = (None, None);
    let mut remote_payload = None;

    if let Some(hash) = &remote_hash {
        // 本地克隆是数据库的派生物，可随时丢弃：一律对齐远端（分叉也以此收敛）。
        git.run(&["checkout", "-B", &branch, hash])?;
        let path = git.dir.join(CONFIG_FILENAME);
        if path.exists() {
            let content = std::fs::read_to_string(&path)?;
            remote_payload = Some(decrypt_remote(&content, &passphrase)?);
        }
        if let Some(line) = git.try_run(&["log", "-1", "--format=%an|%aI", hash])? {
            let mut parts = line.splitn(2, '|');
            remote_device = parts.next().filter(|s| !s.is_empty()).map(String::from);
            remote_time = parts.next().filter(|s| !s.is_empty()).map(String::from);
        }
    }

    let previous = read_sync_state(state);
    let pulled = remote_payload.is_some() && previous.last_commit.as_deref() != remote_hash.as_deref();

    // 远端有本机没见过的配置：先合并进本机，再基于合并结果导出。
    if pulled && !dry_run {
        if let Some(remote) = &remote_payload {
            let vault = vault_for_payload(state, remote)?;
            // 先算好要写的设置（本机设置此时还没被改动），再和数据库一起落盘：
            // 两者要么全部生效、要么全部不变（#35）。
            let local_settings = serde_json::to_value(settings_load_from_disk(state)?)?;
            let mut merged = remote.settings.clone().unwrap_or(Value::Null);
            if merged.is_object() {
                restore_local_keys(&mut merged, &local_settings);
            }
            let settings_value = if merged.is_object() { Some(&merged) } else { None };
            apply_payload_whole(state, remote, false, vault.as_ref(), settings_value, remote.mcp.as_ref())?;
        }
    }

    let (mut local, credentials_skipped, _) = collect_payload(state)?;
    if credentials_skipped > 0 {
        // 同步口令存在保险库里，走到这里说明保险库在同步过程中被锁定了。
        return Err(AppError::Auth("保险库已锁定，无法导出凭据，本次未同步".into()));
    }
    local.settings = Some(sanitized_settings(&settings_load_from_disk(state)?));
    let changed = remote_payload.as_ref().map_or(true, |remote| !same_payload(remote, &local));
    let pushed = changed && !dry_run;

    if pushed {
        let file = encrypt_payload(&local, &passphrase, env!("CARGO_PKG_VERSION"))?;
        let content = serde_json::to_string_pretty(&file)?;
        let path = git.dir.join(CONFIG_FILENAME);
        let tmp = git.dir.join(format!("{CONFIG_FILENAME}.tmp"));
        std::fs::write(&tmp, &content)?;
        std::fs::rename(&tmp, &path)?;

        let device = cfg.device_name.trim();
        let device = if device.is_empty() { default_device_name() } else { device.to_string() };
        let counts = BackupCounts::from_payload(&local);
        let message = format!(
            "sync: {device} {} (会话 {} / 凭据 {} / 数据库 {} / 桌面 {})",
            chrono::Local::now().format("%Y-%m-%d %H:%M"),
            counts.sessions,
            counts.credentials,
            counts.db_profiles,
            counts.desktops
        );
        git.run(&["add", CONFIG_FILENAME])?;
        git.run(&["commit", "-m", &message])?;
        git.run(&["push", "-u", "origin", &branch])?;
    }

    if !dry_run {
        let latest = git.try_run(&["rev-parse", "--verify", "--quiet", &remote_ref])?;
        let state_path = sync_dir(state);
        std::fs::create_dir_all(&state_path)?;
        json_store::write_json(
            &state_path.join(STATE_FILENAME),
            &SyncState {
                last_commit: latest,
                last_sync_at: Some(chrono::Utc::now().to_rfc3339()),
            },
        )?;
    }

    Ok(SyncReport {
        dry_run,
        remote_exists: remote_payload.is_some(),
        pulled,
        pushed,
        counts: BackupCounts::from_payload(&local),
        remote_device,
        remote_time,
    })
}

/// 解密远端配置；口令不符时给出可操作的提示。
fn decrypt_remote(content: &str, passphrase: &str) -> AppResult<BackupPayload> {
    decrypt_payload(content, passphrase).map_err(|e| match e {
        AppError::Auth(_) => AppError::InvalidInput(format!(
            "同步口令与仓库中已有配置不匹配，无法解密。请在各设备使用同一个同步口令；\
             若旧口令已遗失，可删除远端仓库的 {CONFIG_FILENAME} 后由本机重新推送（历史提交仍为旧口令加密）"
        )),
        other => other,
    })
}

// ===========================================================================
// 命令
// ===========================================================================

/// 读取同步配置与状态。
#[tauri::command]
pub async fn config_sync_load(state: State<'_, AppState>) -> AppResult<ConfigSyncView> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || build_view(&app.state::<AppState>()))
        .await
        .map_err(|e| AppError::Ssh(format!("读取同步配置任务失败: {}", e)))?
}

/// 保存同步配置与机密。
///
/// `token` / `passphrase`：`None` = 保持不变，空串 = 清除，非空 = 覆盖（需保险库已解锁）。
#[tauri::command]
pub async fn config_sync_save(
    config: ConfigSyncSettings,
    token: Option<String>,
    passphrase: Option<String>,
    state: State<'_, AppState>,
) -> AppResult<ConfigSyncView> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let mut config = config;
        (config.repo_url, config.branch) = validate_config(&config)?;
        if let Some(p) = passphrase.as_deref().filter(|p| !p.is_empty()) {
            if p.len() < 6 {
                return Err(AppError::InvalidInput("同步口令至少 6 位".into()));
            }
        }

        // 非机密项并入 settings.json（读-改-写，保留其它字段与另一实例的修改）。
        let mut settings = settings_load_from_disk(&state)?;
        settings.config_sync = config.clone();
        let path = state.settings_path.join(crate::config::SETTINGS_FILENAME);
        json_store::write_json(&path, &settings)?;
        crate::config::settings_invalidate_cache(&state);

        // 机密项：有改动才需要保险库。
        if token.is_some() || passphrase.is_some() {
            let vault = vault_unlocked(&state)?;
            let mut encrypted = read_secrets_encrypted(&state)?;
            let seal = |plain: &str| -> AppResult<String> {
                let blob = vault.encrypt_str(plain)?;
                Ok(CredentialVault::encode_blob(&blob)?)
            };
            if let Some(t) = token.as_deref() {
                encrypted.token = if t.is_empty() { None } else { Some(seal(t)?) };
            }
            if let Some(p) = passphrase.as_deref() {
                encrypted.passphrase = if p.is_empty() { None } else { Some(seal(p)?) };
            }
            let dir = sync_dir(&state);
            std::fs::create_dir_all(&dir)?;
            json_store::write_json(&dir.join(SECRETS_FILENAME), &encrypted)?;
        }
        build_view(&state)
    })
    .await
    .map_err(|e| AppError::Ssh(format!("保存同步配置任务失败: {}", e)))?
}

/// 执行一次同步。`dry_run = true` 只连接远端并比对，不写本机数据、不提交。
#[tauri::command]
pub async fn config_sync_run(dry_run: bool, state: State<'_, AppState>) -> AppResult<SyncReport> {
    let result = config_sync_run_impl(dry_run, state.inner()).await;
    // 审计：同步会让本机数据与远端仓库互换；试运行只比对不写，不记。
    if !dry_run {
        let ok = result.is_ok();
        crate::audit::security(
            state.inner(),
            "config-sync",
            "config_sync",
            "配置同步",
            if ok {
                "执行配置同步（拉取 + 推送）".to_string()
            } else {
                "配置同步失败".to_string()
            },
            serde_json::json!({ "report": result.as_ref().ok() }),
            &result,
        );
    }
    result
}

/// [`config_sync_run`] 的实现（审计包装见命令本体）。
async fn config_sync_run_impl(dry_run: bool, state: &AppState) -> AppResult<SyncReport> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let _guard = SYNC_LOCK.try_lock().ok_or_else(|| {
            AppError::InvalidInput("已有一次同步正在进行，请稍候".into())
        })?;
        sync_inner(&state, dry_run)
    })
    .await
    .map_err(|e| AppError::Ssh(format!("配置同步任务失败: {}", e)))?
}

/// 断开同步：删除本地克隆、机密与同步状态（不动远端仓库与本机数据）。
#[tauri::command]
pub async fn config_sync_disconnect(state: State<'_, AppState>) -> AppResult<()> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let _guard = SYNC_LOCK.try_lock().ok_or_else(|| {
            AppError::InvalidInput("已有一次同步正在进行，请稍候".into())
        })?;
        std::fs::remove_dir_all(sync_dir(&state)).or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Ok(())
            } else {
                Err(e.into())
            }
        })
    })
    .await
    .map_err(|e| AppError::Ssh(format!("断开同步任务失败: {}", e)))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(repo_url: &str) -> ConfigSyncSettings {
        ConfigSyncSettings {
            repo_url: repo_url.into(),
            ..Default::default()
        }
    }

    #[test]
    fn validates_repo_url_and_branch() {
        // 空分支回退 main。
        let (url, branch) = validate_config(&cfg("https://github.com/a/b.git")).unwrap();
        assert_eq!((url.as_str(), branch.as_str()), ("https://github.com/a/b.git", "main"));
        assert!(validate_config(&cfg("")).is_err());
        // 选项注入 / 非法地址。
        assert!(validate_config(&cfg("--upload-pack=evil")).is_err());
        assert!(validate_config(&cfg("https://a b/x.git")).is_err());
        assert!(validate_config(&cfg("ftp://host/x.git")).is_err());
        let mut bad = cfg("https://github.com/a/b.git");
        bad.branch = "-x".into();
        assert!(validate_config(&bad).is_err());
        bad.branch = "a..b".into();
        assert!(validate_config(&bad).is_err());
        bad.branch = "feature/x".into();
        assert_eq!(validate_config(&bad).unwrap().1, "feature/x");
    }

    #[test]
    fn local_keys_are_stripped_and_restored() {
        let mut settings = Settings::default();
        settings.sidebar_width = 321.0;
        settings.terminal.download_dir = "D:/downloads".into();
        settings.config_sync.device_name = "dev-A".into();
        settings.close_to_tray = false;
        let full = serde_json::to_value(&settings).unwrap();

        let synced = sanitized_settings(&settings);
        assert!(synced.get("sidebarWidth").is_none());
        assert!(synced.pointer("/terminal/downloadDir").is_none());
        assert!(synced.pointer("/configSync/deviceName").is_none());
        // 非本机专属的键保留。
        assert_eq!(synced.get("closeToTray"), Some(&json!(false)));

        // 远端设置（另一台设备）导入时回填本机值，其余沿用远端。
        let mut remote = sanitized_settings(&Settings::default());
        restore_local_keys(&mut remote, &full);
        assert_eq!(remote.get("sidebarWidth"), Some(&json!(321.0)));
        assert_eq!(remote.pointer("/terminal/downloadDir"), Some(&json!("D:/downloads")));
        assert_eq!(remote.pointer("/configSync/deviceName"), Some(&json!("dev-A")));
        let parsed: Settings = serde_json::from_value(remote).unwrap();
        assert_eq!(parsed.sidebar_width, 321.0);
    }

    /// 真实 git 往返：设备 A 推送 → 设备 B 拉取 → B 改动推送 → A 对齐远端。
    /// 机器上没有 git 时跳过。
    #[test]
    fn git_round_trip_across_two_clones() {
        let Ok(git_bin) = find_git() else { return };
        let base = std::env::temp_dir().join(format!("xterm_sync_test_{}", uuid::Uuid::new_v4()));
        let remote = base.join("remote.git");
        let a = Git::new(git_bin.clone(), base.join("a"), None, "t".into(), "t@x".into());
        let b = Git::new(git_bin, base.join("b"), None, "t".into(), "t@x".into());
        let bare = Command::new("git")
            .arg("init")
            .arg("--bare")
            .arg(&remote)
            .output()
            .unwrap();
        assert!(bare.status.success());
        let url = remote.to_string_lossy().into_owned();

        let checkout = |g: &Git, hash: &str| {
            g.run(&["checkout", "-B", "main", hash]).unwrap();
            std::fs::read_to_string(g.dir.join(CONFIG_FILENAME)).unwrap()
        };

        // A：空远端 → 首次推送。
        ensure_repo(&a, &url, "main").unwrap();
        a.run(&["fetch", "--prune", "origin"]).unwrap();
        assert_eq!(a.try_run(&["rev-parse", "--verify", "--quiet", "refs/remotes/origin/main"]).unwrap(), None);
        std::fs::write(a.dir.join(CONFIG_FILENAME), "from-a").unwrap();
        a.run(&["add", CONFIG_FILENAME]).unwrap();
        a.run(&["commit", "-m", "sync: a"]).unwrap();
        a.run(&["push", "-u", "origin", "main"]).unwrap();
        let a_hash = a.run(&["rev-parse", "refs/remotes/origin/main"]).unwrap();

        // B：首次同步，拿到 A 的内容。
        ensure_repo(&b, &url, "main").unwrap();
        b.run(&["fetch", "--prune", "origin"]).unwrap();
        assert_eq!(checkout(&b, &a_hash), "from-a");
        let log = b.run(&["log", "-1", "--format=%an|%aI", &a_hash]).unwrap();
        assert!(log.starts_with("t|"));

        // B 改动并推送；A 落后且本地有分叉提交，仍能对齐远端。
        std::fs::write(b.dir.join(CONFIG_FILENAME), "from-b").unwrap();
        b.run(&["add", CONFIG_FILENAME]).unwrap();
        b.run(&["commit", "-m", "sync: b"]).unwrap();
        b.run(&["push", "origin", "main"]).unwrap();
        std::fs::write(a.dir.join(CONFIG_FILENAME), "a-local").unwrap();
        a.run(&["add", CONFIG_FILENAME]).unwrap();
        a.run(&["commit", "-m", "sync: a2"]).unwrap();
        a.run(&["fetch", "--prune", "origin"]).unwrap();
        let b_hash = a.run(&["rev-parse", "refs/remotes/origin/main"]).unwrap();
        assert_ne!(a_hash, b_hash);
        assert_eq!(checkout(&a, &b_hash), "from-b");

        // 分支设置变更 → 克隆重建。
        ensure_repo(&a, &url, "dev").unwrap();
        assert_eq!(a.run(&["symbolic-ref", "--short", "HEAD"]).unwrap(), "dev");

        std::fs::remove_dir_all(&base).ok();
    }
}
