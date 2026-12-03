//! MCP 的执行实现（MCP 专用）。
//!
//! 外部 MCP 客户端不知道 X-Term 内部的 instanceId / connId，只传"连接名"。本模块
//! 负责：按名查 Session/DbProfile → 解析凭据 → 建立短连接 → 执行 → 返回输出。
//!
//! - [`exec_ssh_by_name`]：SSH exec（参考 `ai::tools::exec_ssh` 的"独立连接"分支，
//!   逐次新建连接）。
//! - [`exec_ssh_by_id`]：SSH exec（会话配置 / 多机模式）。已认证的连接经
//!   [`crate::mcp::conn`] 缓存复用，每条命令仍各开一个 exec 通道。
//! - [`exec_sql_by_name`]：数据库执行（MySQL / PostgreSQL，按 profile.kind 分发；
//!   解析密码 → 直连或 SSH 隧道）。
//! - [`multi_machines_lenient`] / [`multi_resolve`]：多机模式（SSH）的机器清单与
//!   target 路由；[`multi_databases_lenient`] / [`multi_resolve_database`]：多会话
//!   模式（DB）的连接清单与 target 路由，两者同构。
//! - [`list_ssh_sessions_view`] / [`list_db_profiles_view`]：只读元数据视图。
//! - [`list_files_by_id`] / [`upload_file_by_id`] / [`download_file_by_id`]：基于
//!   SFTP 的文件级运维工具（MCP 绑定模式）；`*_direct` 为客户端直连模式。
//! - [`list_files_by_account`] / [`upload_file_by_account`] /
//!   [`download_file_by_account`]：File MCP，基于绑定的文件账号
//!   （S3 / FTP / FTPS / SMB / NFS，仅绑定模式）。
//! - [`exec_ssh_terminal`]：**终端标签页绑定**模式 —— 命令写入用户已打开的终端
//!   PTY 执行（支持 A→B→C 跳板嵌套场景，命令在终端当前所在的远端主机上执行）。
//!
//! 注意 `resolve_credential` / `fetch_db_password` 都是同步的且需要短生命 DB
//! 连接，本模块在调用前集中获取连接、解析凭据后立即释放，不在 `.await` 间持有。

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::time::timeout;

use crate::commands::file_backend::create_backend;
use crate::database::mysql;
use crate::database::postgres;
use crate::database::profiles::{list_db_groups, list_db_profiles, DbProfile};
use crate::database::script_split::ScriptStatement;
use crate::database::sqlfile;
use crate::database::DbConnHandle;
use crate::error::{AppError, AppResult};
use crate::file_backend::FileBackend;
use crate::ssh::client::AuthMethod;
use crate::ssh::sftp::open_sftp;
use crate::state::{AppState, TerminalSession};
use crate::storage::file_accounts_repo::{get_file_account, FileAccount};
use crate::storage::sessions_repo::{get_session, list_sessions, Session};

/// exec_ssh 默认单命令执行超时（秒）。工具参数 timeoutSeconds 可覆盖。
pub const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 30;
/// exec_ssh 单命令执行超时上限（秒，timeoutSeconds 参数的钳制值）。
pub const MAX_EXEC_TIMEOUT_SECS: u64 = 300;
/// SFTP 文件操作超时（5 分钟）。文件传输比单条命令耗时，给较大余量。
const SFTP_OP_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// File MCP 收尾（FTP 的 QUIT / SMB 断开共享 / NFS UMOUNT）的等待上限。
const FILE_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// SQL 执行超时（120 秒）。
///
/// 必须加：`exec_sql` 持有 `call_slots` 并发许可（16 个），一条挂死语句
///（`SELECT SLEEP(99999)`、锁等待、大表扫描）会无限期占住许可，16 条即可让
/// 该 MCP 服务对所有客户端拒绝服务。白名单模式下 SELECT 形态还免确认。
const SQL_EXEC_TIMEOUT: Duration = Duration::from_secs(120);

// ===========================================================================
// 视图（不含敏感字段）
// ===========================================================================

/// SSH 会话的只读视图（不含密码/密钥）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshSessionView {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
}

/// DB profile 的只读视图（不含密码/凭据 id）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbProfileView {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub database: Option<String>,
}

/// 列出所有 SSH 会话配置（不含敏感字段）。
pub fn list_ssh_sessions_view(state: &AppState) -> AppResult<Vec<SshSessionView>> {
    let conn = state.conn()?;
    let sessions = list_sessions(&conn)?;
    Ok(sessions
        .into_iter()
        .filter(|s| s.protocol == "ssh")
        .map(|s| SshSessionView {
            id: s.id,
            name: s.name,
            host: s.host,
            port: s.port,
            username: s.username,
        })
        .collect())
}

/// 列出所有 DB profile（不含敏感字段）。
pub fn list_db_profiles_view(state: &AppState) -> AppResult<Vec<DbProfileView>> {
    let conn = state.conn()?;
    let profiles = list_db_profiles(&conn)?;
    Ok(profiles
        .into_iter()
        .map(|p| DbProfileView {
            id: p.id,
            name: p.name,
            host: p.host,
            port: p.port,
            username: p.username,
            database: p.default_database,
        })
        .collect())
}

// ===========================================================================
// 按名查找配置
// ===========================================================================

/// 按 name 查 SSH Session；不存在则报错。
fn find_session_by_name(state: &AppState, name: &str) -> AppResult<Session> {
    let conn = state.conn()?;
    crate::storage::sessions_repo::get_session_by_name(&conn, name)?
        .filter(|s| s.protocol == "ssh")
        .ok_or_else(|| AppError::NotFound(format!("找不到名为 `{}` 的 SSH 会话配置", name)))
}

/// 按 name 查 DbProfile；不存在则报错。
fn find_profile_by_name(state: &AppState, name: &str) -> AppResult<DbProfile> {
    let conn = state.conn()?;
    crate::database::profiles::get_db_profile_by_name(&conn, name)?
        .ok_or_else(|| AppError::NotFound(format!("找不到名为 `{}` 的数据库配置", name)))
}

// --- 按 id 查（MCP 绑定模式：用户在页面把某个 MCP 绑定到一个具体资源 id） ---

/// 按 id 查 SSH Session；不存在则报错。
fn find_session_by_id(state: &AppState, id: &str) -> AppResult<Session> {
    let conn = state.conn()?;
    crate::storage::sessions_repo::get_session(&conn, id)?
        .filter(|s| s.protocol == "ssh")
        .ok_or_else(|| AppError::NotFound(format!("找不到 id 为 `{}` 的 SSH 会话配置", id)))
}

/// 按 id 查 DbProfile；不存在则报错。
fn find_profile_by_id(state: &AppState, id: &str) -> AppResult<DbProfile> {
    let conn = state.conn()?;
    crate::database::profiles::get_db_profile(&conn, id)?
        .ok_or_else(|| AppError::NotFound(format!("找不到 id 为 `{}` 的数据库配置", id)))
}

/// 按 id 查 SSH 会话的展示名（供前端确认浮层标注来源；找不到时返回占位）。
pub fn session_name_by_id(state: &AppState, id: &str) -> String {
    find_session_by_id(state, id)
        .map(|s| s.name)
        .unwrap_or_else(|_| "(未知会话)".into())
}

/// 按 id 查 DB profile 的展示名（供前端确认浮层标注来源）。
pub fn profile_name_by_id(state: &AppState, id: &str) -> String {
    find_profile_by_id(state, id)
        .map(|p| p.name)
        .unwrap_or_else(|_| "(未知数据库)".into())
}

/// 按 profile id 取归一化的数据库方言（`mysql` / `postgres` / `sqlite`）；查不到回退 `mysql`。
pub fn profile_kind_by_id(state: &AppState, id: &str) -> String {
    find_profile_by_id(state, id)
        .map(|p| crate::database::normalize_kind(&p.kind).to_string())
        .unwrap_or_else(|_| "mysql".into())
}

// ===========================================================================
// 多机模式（multi）：绑定一组 SSH 会话，由外部 AI 按 target 参数自选目标
// ===========================================================================

/// 多机模式下的一台机器（不含敏感字段）。
///
/// `display_name` 是对外（工具参数 target / 确认卡片 / 日志）使用的目标名：
/// 唯一会话名直接用；勾选集合内重名的会话加 `#序号` 后缀（按 id 字典序稳定编号）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiMachine {
    /// 对外目标名（target 参数用它匹配）。
    pub display_name: String,
    /// SSH 会话配置 id（执行时按它解析凭据建短连接）。
    pub id: String,
    /// 原始会话名（可能重名）。
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// 用户标签（供 AI 语义路由，如 "nginx"、"生产"）。
    pub tags: Option<String>,
}

/// 为一组 (id, name) 生成去重展示名：唯一名保持原名；重名组内按 id 字典序
/// 加 `#k`（k 从 1 起）。纯函数，独立单测覆盖。
fn disambiguate_display_names(entries: &[(String, String)]) -> Vec<String> {
    // 统计每个名字出现的会话 id（排好序），重名组内按序编号。
    use std::collections::BTreeMap;
    let mut by_name: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, name) in entries {
        by_name.entry(name.as_str()).or_default().push(id.as_str());
    }
    entries
        .iter()
        .map(|(id, name)| {
            let ids = &by_name[name.as_str()];
            if ids.len() == 1 {
                name.clone()
            } else {
                // BTreeMap 值内的 Vec 保持插入顺序；这里按 id 排序保证编号稳定。
                let mut sorted = ids.clone();
                sorted.sort_unstable();
                let idx = sorted
                    .iter()
                    .position(|x| *x == id.as_str())
                    .unwrap_or_default();
                format!("{}#{}", name, idx + 1)
            }
        })
        .collect()
}

/// 解析多机模式的机器清单（按绑定 id 集合）。
///
/// - 过滤非 SSH 协议的 id（配置被改坏的兜底）；
/// - `strict = true`（启动 / 主动勾选校验）：任何一个 id 查不到（会话已删除）
///   都报错并列出缺失项；
/// - `strict = false`（执行期 / tools/list / 日志）：**降级**跳过缺失的 id——
///   服务运行中用户删掉一台会话不应导致其余机器全部不可用；全部缺失才报错
///   （此时该 MCP 已无可用目标，需要用户重新勾选）。
/// - 顺序与传入 ids 一致（前端勾选顺序），展示名重名去重见
///   [`disambiguate_display_names`]。
///
/// 返回 `(机器清单, 缺失的 id 列表)`——宽松模式下调用方可把缺失项写进日志。
pub fn multi_machines_lenient(
    state: &AppState,
    ids: &[String],
    strict: bool,
) -> AppResult<(Vec<MultiMachine>, Vec<String>)> {
    let conn = state.conn()?;
    let mut sessions = Vec::new();
    let mut missing = Vec::new();
    for id in ids {
        match get_session(&conn, id)? {
            Some(s) if s.protocol == "ssh" => sessions.push(s),
            Some(_) => {} // 非 SSH 会话：跳过（多选 UI 只允许 SSH，配置手改的兜底）
            None => missing.push(id.clone()),
        }
    }
    if (strict || sessions.is_empty()) && !missing.is_empty() {
        return Err(AppError::NotFound(format!(
            "以下 SSH 会话已不存在，请重新勾选：{}",
            missing.join("、")
        )));
    }
    if !missing.is_empty() {
        log::warn!(
            "[mcp] 多机模式部分机器已不存在（已跳过，其余照常可用）：{}",
            missing.join("、")
        );
    }
    let entries: Vec<(String, String)> = sessions
        .iter()
        .map(|s| (s.id.clone(), s.name.clone()))
        .collect();
    let display_names = disambiguate_display_names(&entries);
    Ok((
        sessions
            .into_iter()
            .zip(display_names)
            .map(|(s, display_name)| MultiMachine {
                display_name,
                id: s.id,
                name: s.name,
                host: s.host,
                port: s.port,
                username: s.username,
                tags: s.tags,
            })
            .collect(),
        missing,
    ))
}

/// [`multi_machines_lenient`] 的严格便捷封装（忽略缺失列表，只要有缺失即报错）。
pub fn multi_machines(state: &AppState, ids: &[String]) -> AppResult<Vec<MultiMachine>> {
    multi_machines_lenient(state, ids, true).map(|(machines, _)| machines)
}

/// 按 target（展示名）在机器清单中定位会话 id。
///
/// 找不到时返回包含全部可用目标名的错误（回填给模型，它会自行改用正确值）。
pub fn multi_resolve<'a>(
    machines: &'a [MultiMachine],
    target: &str,
) -> AppResult<&'a MultiMachine> {
    resolve_by_display_name(machines, target, |m| &m.display_name, "机器")
}

/// 按 target（展示名）在清单内定位条目（多机 / 多会话模式共用）。
///
/// 找不到时返回包含全部可用目标名的错误（回填给模型，它会自行改用正确值）；
/// `what` 是目标的叫法（「机器」/「数据库连接」），只用于错误文案。
fn resolve_by_display_name<'a, T>(
    items: &'a [T],
    target: &str,
    display: impl Fn(&T) -> &str,
    what: &str,
) -> AppResult<&'a T> {
    items.iter().find(|m| display(m) == target).ok_or_else(|| {
        AppError::InvalidInput(format!(
            "target `{target}` 不在已授权的{what}列表中。可用目标：{}",
            items
                .iter()
                .map(|m| display(m))
                .collect::<Vec<_>>()
                .join("、")
        ))
    })
}

// ===========================================================================
// 多会话模式（multi，DB kind）：勾选一组数据库连接，由外部 AI 按 target 参数自选目标
// ===========================================================================

/// 多会话模式下的一个数据库目标（不含敏感字段）。
///
/// `display_name` 是对外（工具参数 target / 确认卡片 / 日志）使用的目标名：
/// 唯一连接名直接用；勾选集合内重名的连接加 `#序号` 后缀（规则同多机模式）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiDatabase {
    /// 对外目标名（target 参数用它匹配）。
    pub display_name: String,
    /// DB profile id（执行时按它解析凭据建连）。
    pub id: String,
    /// 原始连接名（可能重名）。
    pub name: String,
    /// 方言（归一化后的 mysql / postgres）。
    pub kind: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// 连接的默认库（未设置则为 None：SQL 需带限定名，或调用时传 database 参数）。
    pub database: Option<String>,
    /// 所属分组名（供 AI 语义路由，如「生产」「测试」）。
    pub group: Option<String>,
    /// 是否被用户标记为「只读保护」（仅 DB + multi 模式）：只允许只读 SQL 与
    /// `export_sql`，写语句与 `source_sql` 在后端硬拦截。
    #[serde(default)]
    pub read_only: bool,
}

/// 解析多会话模式的数据库清单（按勾选的 profile id 集合）。
///
/// 与 [`multi_machines_lenient`] 同一套宽松 / 严格语义：
/// - MCP 的 `exec_sql` 只走 MySQL / PostgreSQL 方言，SQLite 连接（本地文件）跳过；
/// - `strict = true`（启动 / 主动勾选校验）：任何一个 id 查不到（连接已删除）都
///   报错并列出缺失项；
/// - `strict = false`（执行期 / tools/list / 日志）：**降级**跳过缺失的 id，全部
///   缺失才报错（此时该 MCP 已无可用目标，需要用户重新勾选）；
/// - 顺序与传入 ids 一致（前端勾选顺序），展示名重名去重见
///   [`disambiguate_display_names`]。
///
/// 返回 `(数据库清单, 缺失的 id 列表)`——宽松模式下调用方可把缺失项写进日志。
pub fn multi_databases_lenient(
    state: &AppState,
    ids: &[String],
    strict: bool,
) -> AppResult<(Vec<MultiDatabase>, Vec<String>)> {
    let conn = state.conn()?;
    let mut profiles: Vec<DbProfile> = Vec::new();
    let mut missing = Vec::new();
    for id in ids {
        match crate::database::profiles::get_db_profile(&conn, id)? {
            Some(p) if crate::database::normalize_kind(&p.kind) != "sqlite" => profiles.push(p),
            Some(_) => {} // SQLite 连接：跳过（MCP 的 exec_sql 不支持）
            None => missing.push(id.clone()),
        }
    }
    if (strict || profiles.is_empty()) && !missing.is_empty() {
        return Err(AppError::NotFound(format!(
            "以下数据库连接已不存在，请重新勾选：{}",
            missing.join("、")
        )));
    }
    if !missing.is_empty() {
        log::warn!(
            "[mcp] 多会话模式部分数据库连接已不存在（已跳过，其余照常可用）：{}",
            missing.join("、")
        );
    }
    // 分组 id → 名称：连同地址一起暴露给模型做语义路由。
    let group_names: HashMap<String, String> = list_db_groups(&conn)?
        .into_iter()
        .map(|g| (g.id, g.name))
        .collect();
    let entries: Vec<(String, String)> = profiles
        .iter()
        .map(|p| (p.id.clone(), p.name.clone()))
        .collect();
    let display_names = disambiguate_display_names(&entries);
    Ok((
        profiles
            .into_iter()
            .zip(display_names)
            .map(|(p, display_name)| MultiDatabase {
                display_name,
                kind: crate::database::normalize_kind(&p.kind).to_string(),
                id: p.id,
                name: p.name,
                host: p.host,
                port: p.port,
                username: p.username,
                database: p.default_database,
                group: p.group_id.and_then(|id| group_names.get(&id).cloned()),
                read_only: false,
            })
            .collect(),
        missing,
    ))
}

/// [`multi_databases_lenient`] 的严格便捷封装（只要有缺失即报错）。
pub fn multi_databases(state: &AppState, ids: &[String]) -> AppResult<Vec<MultiDatabase>> {
    multi_databases_lenient(state, ids, true).map(|(databases, _)| databases)
}

/// 按 target（展示名）在数据库清单中定位连接（多会话模式）。
pub fn multi_resolve_database<'a>(
    databases: &'a [MultiDatabase],
    target: &str,
) -> AppResult<&'a MultiDatabase> {
    resolve_by_display_name(databases, target, |d| &d.display_name, "数据库连接")
}

// ===========================================================================
// exec_ssh_by_name
// ===========================================================================

/// 在指定（按名查到的）SSH 会话对应的服务器上执行一条命令。
///
/// 流程（参考 `ai::tools::exec_ssh` 的独立连接分支）：
/// 1. 按 `session_name` 查 Session 配置。
/// 2. resolve_credential（同步，短生命 DB 连接）。
/// 3. connect_direct → channel_open_session → `channel.exec(false, command)`。
/// 4. 循环 channel.wait() 收集 Data / ExtendedData，去 ANSI，截断 16KB。
/// 5. disconnect，返回输出文本。
///
/// `timeout` 为单命令执行超时（工具参数 timeoutSeconds 解析而来）。
pub async fn exec_ssh_by_name(
    state: &AppState,
    session_name: &str,
    command: &str,
    timeout: Duration,
) -> AppResult<String> {
    let session_config = find_session_by_name(state, session_name)?;
    exec_ssh_with_config(state, session_config, command, timeout).await
}

/// 解析会话配置当前的凭据，并给出凭据指纹（见
/// [`crate::mcp::conn::credential_tag`]）。
///
/// 同步块：保险库读锁与 DB 连接都只在这一个函数里短暂持有，不跨 await。
fn resolve_auth(state: &AppState, session_config: &Session) -> AppResult<(AuthMethod, String)> {
    let auth = {
        let vault = {
            let guard = state.vault_read()?;
            guard
                .as_ref()
                .ok_or_else(|| AppError::Auth("保险库未解锁".into()))?
                .clone()
        };
        let conn = state.conn()?;
        crate::ssh::session::resolve_credential(session_config, &vault, &conn)?.auth_method
    };
    let tag = crate::mcp::conn::credential_tag(&auth)?;
    Ok((auth, tag))
}

/// 在指定（按 id 查到的）SSH 会话对应的服务器上执行一条命令（MCP 会话配置 /
/// 多机模式）。
///
/// 与 [`exec_ssh_by_name`] 的区别在于连接**缓存复用**：首次调用建立连接并认证，
/// 之后的调用复用它（见 [`crate::mcp::conn`]），每条命令仍各开一个 exec 通道。
///
/// 每次调用照旧解析凭据——保险库上锁时不能执行、改了密码 / 密钥后按新凭据
/// 重新认证，这两个前提与逐次新建连接时一致。
pub async fn exec_ssh_by_id(
    state: &AppState,
    session_id: &str,
    command: &str,
    timeout: Duration,
) -> AppResult<String> {
    let session_config = find_session_by_id(state, session_id)?;
    if command.trim().is_empty() {
        return Err(AppError::InvalidInput("command 不能为空".into()));
    }
    log::info!(
        "[mcp] exec_ssh 开始：{}@{}:{}, 命令：{}",
        session_config.username,
        session_config.host,
        session_config.port,
        command
    );
    crate::mcp::conn::exec(
        state,
        &session_config,
        || resolve_auth(state, &session_config),
        command,
        timeout,
    )
    .await
}

// ===========================================================================
// 终端标签页绑定（exec_ssh_terminal）
// ===========================================================================
//
// MCP「终端绑定」模式：绑定的是**已打开的终端标签页**（终端实例 id），命令写入
// 该标签页的 PTY 执行。与短连接模式（exec_ssh_by_id）的区别：
// - 命令在终端当前所在的远端主机上执行，天然支持 A→B→C 跳板嵌套场景
//   （终端里已嵌套 ssh 到 C，命令就会在 C 上执行，无需额外配置跳板链）。
// - 用户在终端里能实时看到 AI 执行的命令和输出（终端可视化）。
//
// 完成检测沿用内部 AI 的"哨兵 echo"机制：把命令包装为 `<cmd>; echo <SENTINEL>`
// 写入 PTY，轮询终端输出环形缓冲直到哨兵出现（命令执行完毕）或 30s 超时。

/// 终端标签页是否存在且为 SSH 终端（MCP「终端绑定」校验用）。
///
/// 仅 SSH 终端支持哨兵执行（Telnet 无 shell 语义，不可靠）。
pub fn ssh_terminal_exists(state: &AppState, instance_id: &str) -> bool {
    state
        .terminals
        .lock()
        .get(instance_id)
        .map_or(false, |t| matches!(t, TerminalSession::Ssh(_)))
}

/// 终端标签页的展示名（确认浮层/日志标注来源用）。
///
/// 优先取该终端对应的会话配置名（如「终端 · 生产机」）；配置已被删除时回退
/// 短 id（`终端 #a1b2c3d4`）。
pub fn terminal_display_name(state: &AppState, instance_id: &str) -> String {
    let cfg_id = state
        .terminals
        .lock()
        .get(instance_id)
        .map(|t| t.session_config_id().to_string());
    match cfg_id {
        Some(cfg) => {
            let name = session_name_by_id(state, &cfg);
            if name != "(未知会话)" {
                format!("终端 · {}", name)
            } else {
                format!("终端 #{}", short_id(instance_id))
            }
        }
        None => format!("终端 #{}", short_id(instance_id)),
    }
}

/// 实例 id 的短形式（前 8 位，展示用）。
fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// 在绑定的终端标签页的 PTY 中执行一条命令（MCP「终端绑定」模式）。
///
/// 流程（参考 `ai::tools::exec_ssh_visual`）：
/// 1. 生成唯一哨兵，把命令包装为 `<cmd>; echo <SENTINEL>` 写入终端 PTY
///    （终端里用户能看到 AI 实际敲的命令和输出）。
/// 2. 轮询终端完整快照，直到"回显行 + echo 输出行"都出现哨兵（或哨兵仅
///    一次且输出停止增长 1s）判定命令执行完毕，最长 30s 超时。
/// 3. 截取回显行之后、哨兵输出行之前的输出，去 ANSI、截断 16KB 后返回。
///
/// 同一终端同时只允许一个调用（`state.mcp_terminal_busy` 互斥，防止并发写
/// 导致输出交叉、哨兵互相干扰）。
pub async fn exec_ssh_terminal(
    state: &AppState,
    instance_id: &str,
    command: &str,
    exec_timeout: Duration,
) -> AppResult<String> {
    use rand::Rng;

    if command.trim().is_empty() {
        return Err(AppError::InvalidInput("command 不能为空".into()));
    }
    if !ssh_terminal_exists(state, instance_id) {
        return Err(AppError::NotFound(format!(
            "终端会话 {} 不存在或已断开（可能已关闭），请重新绑定终端标签页",
            instance_id
        )));
    }

    // 占用该终端：同一终端同一时刻只允许一个调用写入（AI 助手可视化执行与
    // MCP 终端绑定执行共用这把锁）。经 Drop 守卫释放——MCP 请求被取消 /
    // AI 请求被终止（abort）时 future 在 await 点被丢弃，函数末尾的释放代码
    // 不会执行，守卫保证任何路径都释放（否则该终端永久"正被占用"）。
    let Some(_busy_guard) = state.try_lock_terminal(instance_id) else {
        return Err(AppError::InvalidInput(
            "该终端正有另一个命令（AI 助手或 MCP 调用）在执行，请稍后再试".into(),
        ));
    };

    // 整个执行过程包在 async block 里，无论成功/超时/出错都由守卫释放占用。
    let result = async {
        // 生成唯一哨兵（避免与正常输出撞车）。
        let nonce: u64 = rand::thread_rng().gen();
        let sentinel = format!("__XTERM_DONE_{nonce:x}__");

        // 构造实际执行的命令：原命令 + 哨兵 echo。
        // 用 `;` 连接（无论原命令成功与否哨兵都会输出），保证能检测到完成。
        // 多行 / heredoc 用 eval 包成单行（与 AI 可视化执行同一处理，见
        // crate::ai::tools::visual_exec_text）：否则 heredoc 失配会把共享终端卡在
        // 续行提示符，之后所有命令被当正文吞掉。
        let cmd = command.trim_end_matches(['\n', '\r']);
        let exec_text = crate::ai::tools::visual_exec_text(cmd);
        let wrapped = format!("{exec_text}; echo {sentinel}\n");

        log::info!(
            "[mcp] exec_ssh（终端绑定）开始：终端 {}, 命令：{}",
            instance_id,
            command
        );

        // 写入 PTY 前记录累计字节基准（同一把锁内先记基准再写，保证命令回显
        // 与输出都落在基准之后的窗口里）。
        // 按终端编码设置转码（GBK 等远端下中文命令不乱码；哨兵为 ASCII 恒等）。
        // 在 terminals 锁**外**读取设置并转码，避免 terminals → settings_cache
        // 的锁嵌套。
        let write_bytes = {
            let label = crate::config::settings_load_inner(state)
                .map(|s| s.terminal.encoding)
                .unwrap_or_default();
            crate::encoding::encode_input(&label, wrapped.as_bytes())
        };
        // 锁内只记基准 + 取写确认 receiver：本地终端的同步写在 PTY 管道满且
        // 子进程不读时会无限阻塞，发生在 terminals 锁内会连锁冻结所有终端
        // 命令（resize/attach/断开全部排队）。锁外等待写完成（15s 超时兜底）。
        let (base, ack_rx) = {
            let terminals = state.terminals.lock();
            match terminals.get(instance_id) {
                Some(t) => {
                    let base = t.total_output_bytes();
                    match t.write_with_ack(write_bytes) {
                        Ok(rx) => (base, rx),
                        Err(e) => return Err(AppError::Ssh(format!("写入终端失败: {e}"))),
                    }
                }
                None => {
                    return Err(AppError::NotFound(format!(
                        "终端会话 {instance_id} 已断开"
                    )))
                }
            }
        };
        match tokio::time::timeout(Duration::from_secs(15), ack_rx).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                return Err(AppError::Ssh("终端 reader 已退出，写入未确认".into()));
            }
            Err(_) => {
                return Err(AppError::Ssh(
                    "写入终端超时（15 秒），终端可能已卡死，建议断开重连".into(),
                ));
            }
        }

        // 轮询等待命令执行完毕（timeoutSeconds 可调，默认 30 秒）。
        // 完成信号（与 ai::tools::exec_ssh_visual 对齐）：
        // - 哨兵出现 ≥2 次：命令回显行与 echo 输出行都已出现，命令已结束；
        // - 哨兵只出现 1 次且**不在回显行**（无回显 shell、长命令折行拆断
        //   回显行内的哨兵、或回显行已滚出环形缓冲），且输出停止增长一段
        //   时间：echo 输出行即唯一哨兵，输出停止即视为结束；
        // - 其它情况继续等待。哨兵在回显行里的特征：PTY 回显的是包装后的
        //   `cmd; echo SENTINEL`，整行包含 `echo <SENTINEL>`；真正的 echo
        //   输出行则只是哨兵本身，二者由此区分。
        //
        // 注意必须用 full_snapshot()（整个环形缓冲）而不是 snapshot(0)
        // （8KiB 窗口）：输出稍大回显行就会被窗口截没，误判完成。
        let echo_marker = format!("echo {sentinel}");
        const POLL_INTERVAL: Duration = Duration::from_millis(200);
        /// 哨兵出现且输出停止后，视为执行完成的静默宽限时间。
        const SILENCE_GRACE: Duration = Duration::from_secs(1);
        let deadline = std::time::Instant::now() + exec_timeout;
        #[allow(unused_assignments)]
        let mut snapshot = String::new();
        let mut last_total = 0usize;
        let mut silence_since = std::time::Instant::now();
        loop {
            tokio::time::sleep(POLL_INTERVAL).await;
            // 输出未增长时跳过 full_snapshot：无新字节则哨兵状态不可能变化，
            // 直接复用上一轮结论——长命令挂起/等待输入期间，把轮询的锁内重活
            // （256KiB 环形缓冲全量拷贝 + 全串哨兵扫描）降为一次计数读取。
            let (snap, total) = {
                let terminals = state.terminals.lock();
                match terminals.get(instance_id) {
                    Some(t) => {
                        let total = t.total_output_bytes();
                        if total == last_total {
                            (None, total)
                        } else {
                            (Some(t.full_snapshot()), total)
                        }
                    }
                    None => {
                        return Err(AppError::NotFound(format!(
                            "终端会话 {instance_id} 已断开"
                        )))
                    }
                }
            };
            if let Some(s) = snap {
                snapshot = s;
            }

            let occurrences = snapshot.matches(&sentinel).count();
            // 常规 shell：回显行 + echo 输出行都出现 → 命令已结束。
            if occurrences >= 2 {
                break;
            }
            // 无回显 shell / 回显行已滚出缓冲：哨兵只出现一次（echo 输出行），
            // 且输出停止增长一段时间 → 命令已结束。
            if occurrences == 1
                && !crate::ai::tools::sentinel_in_echo_line(&snapshot, &sentinel, &echo_marker)
                && total == last_total
                && silence_since.elapsed() >= SILENCE_GRACE
            {
                break;
            }
            // 输出仍在增长 → 重置静默计时。
            if total != last_total {
                silence_since = std::time::Instant::now();
            }
            last_total = total;

            if std::time::Instant::now() >= deadline {
                // 超时：先补发 Ctrl-C，把仍在运行的前台程序（top/less/tail -f 等）
                // 打断，避免它继续占着共享终端（2026-11-25 审查 B1）。
                let interrupted =
                    crate::ai::tools::write_terminal_raw(state, instance_id, vec![0x03]).await;
                if interrupted {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                // 返回基准之后已收集的输出（可能命令还在跑或卡住等输入）。
                let (window, overflow) = {
                    let terminals = state.terminals.lock();
                    match terminals.get(instance_id) {
                        Some(t) => t.snapshot_after(base),
                        None => {
                            return Err(AppError::NotFound(format!(
                                "终端会话 {instance_id} 已断开"
                            )))
                        }
                    }
                };
                let cleaned = strip_ansi(&window);
                let mut result = format!(
                    "命令已写入终端执行，但 {} 秒内未检测到完成（可能仍在运行或等待输入）。{}目前输出：\n{}",
                    exec_timeout.as_secs(),
                    if interrupted {
                        "已发送 Ctrl-C 尝试中断它。"
                    } else {
                        ""
                    },
                    crate::ai::tools::truncate_output_for_mcp(&cleaned)
                );
                if overflow {
                    result.push_str(&crate::ai::tools::output_overflow_note());
                }
                return Ok(result);
            }
        }

        // 取"写入点之后"的输出窗口，清掉命令回显与哨兵行
        // （与 ai::tools::exec_ssh_visual 共用同一套清理逻辑）。
        let (window, overflow) = {
            let terminals = state.terminals.lock();
            match terminals.get(instance_id) {
                Some(t) => t.snapshot_after(base),
                None => {
                    return Err(AppError::NotFound(format!(
                        "终端会话 {instance_id} 已断开"
                    )))
                }
            }
        };
        let cleaned = crate::ai::tools::clean_window(&strip_ansi(&window), &exec_text, &sentinel);
        let mut result = crate::ai::tools::truncate_output_for_mcp(&cleaned);
        if overflow {
            result.push_str(&crate::ai::tools::output_overflow_note());
        }
        Ok(result)
    }
    .await;

    // 占用由 _busy_guard 的 Drop 释放（正常返回 / 错误 / 超时 / abort / panic）。
    result
}

/// 在调用方指定的服务器上执行一条命令（MCP 客户端直连模式）。
///
/// 与 [`exec_ssh_with_config`] 的区别：host/port/username/密码直接由调用方在工具
/// 参数中传入，不经过本地会话配置与 vault 解析。密码仅本次连接使用，不缓存、
/// 不落日志、不写入任何配置文件。
pub async fn exec_ssh_direct(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    command: &str,
    state: AppState,
    timeout: Duration,
) -> AppResult<String> {
    if command.trim().is_empty() {
        return Err(AppError::InvalidInput("command 不能为空".into()));
    }
    if password.is_empty() {
        return Err(AppError::Auth("password 不能为空".into()));
    }
    log::info!(
        "[mcp] exec_ssh（直连）开始：{}@{}:{}, 命令：{}",
        username,
        host,
        port,
        command
    );
    exec_ssh_with_auth(
        host,
        port,
        username,
        // 直连模式没有会话配置，二次认证弹窗仅展示 host:port。
        "direct",
        AuthMethod::password(password.to_string()),
        command,
        state,
        timeout,
    )
    .await
}

/// 共用的"解析凭据 → 建连 → exec → 收集输出"实现（by_name 委托到此；by_id 走
/// 连接缓存复用，见 [`exec_ssh_by_id`]）。
///
/// 流程参考 `ai::tools::exec_ssh` 的独立连接分支：
/// 1. resolve_credential（同步，短生命 DB 连接）。
/// 2. connect_direct → channel_open_session → `channel.exec(false, command)`。
/// 3. 循环 channel.wait() 收集 Data / ExtendedData，去 ANSI，截断 16KB。
/// 4. disconnect，返回输出文本。整个过程用 30s 超时包裹。
async fn exec_ssh_with_config(
    state: &AppState,
    session_config: Session,
    command: &str,
    timeout: Duration,
) -> AppResult<String> {
    if command.trim().is_empty() {
        return Err(AppError::InvalidInput("command 不能为空".into()));
    }

    // 解析凭据（同步块，DB 连接短生命）。
    let resolved = {
        let vault = {
            let guard = state.vault_read()?;
            guard
                .as_ref()
                .ok_or_else(|| AppError::Auth("保险库未解锁".into()))?
                .clone()
        };
        let conn = state.conn()?;
        crate::ssh::session::resolve_credential(&session_config, &vault, &conn)?
    };

    log::info!(
        "[mcp] exec_ssh 开始：{}@{}:{}, 命令：{}",
        session_config.username,
        session_config.host,
        session_config.port,
        command
    );

    exec_ssh_with_auth(
        &session_config.host,
        session_config.port,
        &session_config.username,
        &session_config.id,
        resolved.auth_method,
        command,
        state.clone(),
        timeout,
    )
    .await
}

/// 共用的"建连 → exec → 收集输出"实现（by_config / direct 都委托到此）。
///
/// 流程：connect_direct → channel_open_session → `channel.exec(false, command)` →
/// 循环 channel.wait() 收集 Data / ExtendedData（去 ANSI，截断 16KB）→ disconnect。
/// 整个过程用 `timeout`（工具参数 timeoutSeconds，默认 30s、上限 300s）包裹。
/// `auth` 由调用方决定（vault 解析 / 参数直传）。
/// `session_config_id` 用于二次认证弹窗展示；直连模式传占位串。
#[allow(clippy::too_many_arguments)]
async fn exec_ssh_with_auth(
    host: &str,
    port: u16,
    username: &str,
    session_config_id: &str,
    auth: AuthMethod,
    command: &str,
    state: AppState,
    timeout: Duration,
) -> AppResult<String> {
    // 连接 + exec（timeoutSeconds 可调，默认 30 秒）。
    let run = async {
        let handle = crate::ssh::client::connect_direct(
            host,
            port,
            username,
            session_config_id,
            auth,
            state,
        )
        .await?;

        let mut channel = handle
            .channel_open_session()
            .await
            .map_err(|e| AppError::Ssh(format!("打开 channel 失败: {}", e)))?;

        // russh 0.45: exec(want_reply: bool, command: &str)。
        channel
            .exec(false, command)
            .await
            .map_err(|e| AppError::Ssh(format!("exec 失败: {}", e)))?;

        // 收集输出（与 AI 工具的独立连接 exec_ssh 共用同一套：上限、截断提示、退出码）。
        let out = crate::ai::tools::collect_exec_output(&mut channel).await;

        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "bye", "en")
            .await;

        Ok::<_, AppError>(out)
    };

    match tokio::time::timeout(timeout, run).await {
        Ok(Ok(out)) => Ok(crate::ai::tools::render_exec_output(out)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(AppError::Ssh(format!(
            "exec_ssh 执行超时（{}s）",
            timeout.as_secs()
        ))),
    }
}

// ===========================================================================
// exec_sql_by_name
// ===========================================================================

/// 在指定（按名查到的）DB profile 对应的数据库上执行 SQL。
///
/// 流程：
/// 1. 按 `profile_name` 查 DbProfile。
/// 2. 取数据库密码（`credential_id` → `credentials` 表 → vault 解密）。
/// 3. 若 profile 指定了 `ssh_session_config_id`，先建立 SSH 隧道再连数据库；
///    否则直连。MySQL / PostgreSQL 按 profile.kind 分发。
/// 4. 执行 SQL（限制返回行数 = `limit`），结果格式化为对齐文本表格。
pub async fn exec_sql_by_name(
    state: &AppState,
    profile_name: &str,
    sql: &str,
    limit: u32,
) -> AppResult<String> {
    let profile = find_profile_by_name(state, profile_name)?;
    exec_sql_with_profile(state, profile, sql, limit, None).await
}

/// 在指定（按 id 查到的）DB profile 对应的数据库上执行 SQL（MCP 绑定模式）。
///
/// `database`：若为 Some，覆盖 profile 的 default_database（绑定模式为绑定的具体库；
/// 多会话模式为调用方传的 database 参数，缺省用连接自身的默认库）。
pub async fn exec_sql_by_id(
    state: &AppState,
    profile_id: &str,
    sql: &str,
    limit: u32,
    database: Option<&str>,
) -> AppResult<String> {
    let profile = find_profile_by_id(state, profile_id)?;
    exec_sql_with_profile(state, profile, sql, limit, database).await
}

/// 共用的"取密码 → 建连 → 执行 → 关闭"实现（by_name / by_id 都委托到此）。
///
/// `database_override`：若为 Some，覆盖 profile.default_database（MCP 绑定具体库）。
async fn exec_sql_with_profile(
    state: &AppState,
    profile: DbProfile,
    sql: &str,
    limit: u32,
    database_override: Option<&str>,
) -> AppResult<String> {
    if sql.trim().is_empty() {
        return Err(AppError::InvalidInput("sql 不能为空".into()));
    }

    // 确定实际使用的数据库：override 优先，否则用 profile 的 default_database。
    let effective_db: Option<&str> = database_override.or(profile.default_database.as_deref());

    // SQL 全文可能含敏感数据（INSERT/UPDATE 的明文值），日志只记前 200 字符。
    log::info!(
        "[mcp] exec_sql 开始：{}@{}:{}/{}, SQL: {}",
        profile.username,
        profile.host,
        profile.port,
        effective_db.unwrap_or(""),
        truncate_log(&sql, 200)
    );

    // 建立连接（按 kind 分发方言；SSH 隧道流程共用，见 connect_profile）。
    let conn_obj = connect_profile(state, &profile, effective_db).await?;

    // USE 语句拦截：MySQL prepared 协议不支持 USE（1295）、PG 无 USE 语句；
    // MCP 是一次性连接、无跨语句状态，切换成功后连接立即关闭，直接返回
    // 成功消息，避免把协议错误抛给调用方。
    if let Some(use_db) = crate::database::mysql::parse_use_statement(sql) {
        let res = conn_obj.use_database(use_db.as_deref()).await;
        conn_obj.close().await;
        return match res {
            Ok(()) => Ok(match use_db {
                Some(db) => format!("已切换到数据库 `{db}`（本次连接）"),
                None => "USE 语句缺少库名".into(),
            }),
            Err(e) => Err(e),
        };
    }

    // 执行并立即关闭连接（MCP 模式不缓存连接池）。
    // 超时兜底：挂死语句会无限期占住并发许可（见 SQL_EXEC_TIMEOUT）。
    let res = match timeout(SQL_EXEC_TIMEOUT, conn_obj.execute(sql, limit)).await {
        Ok(r) => r,
        Err(_) => Err(AppError::Storage(format!(
            "SQL 执行超过 {} 秒已中止，请缩小查询范围或分批执行",
            SQL_EXEC_TIMEOUT.as_secs()
        ))),
    };
    conn_obj.close().await;

    let qr = res?;
    Ok(format_query_result(&qr))
}

/// 按 profile 建立连接：解析密码（vault 解密）→ 直连或 SSH 隧道，按 kind 分发
/// 方言。`database` 为 `None` 时用 profile 的默认库。
///
/// exec_sql / export_sql / source_sql 共用；每次调用新建连接、用完即关（MCP 模式
/// 不缓存连接）。
pub async fn connect_profile(
    state: &AppState,
    profile: &DbProfile,
    database: Option<&str>,
) -> AppResult<DbConnHandle> {
    let database = database.or(profile.default_database.as_deref());

    // 取数据库密码（同步块）。
    let db_pass = {
        let cred_id = profile.credential_id.as_ref().ok_or_else(|| {
            AppError::Auth(format!("DB profile `{}` 缺少 credential_id", profile.name))
        })?;
        let vault = {
            let guard = state.vault_read()?;
            guard
                .as_ref()
                .ok_or_else(|| AppError::Auth("保险库未解锁".into()))?
                .clone()
        };
        let conn = state.conn()?;
        crate::database::fetch_db_password(&conn, cred_id, &vault)?
    };

    match crate::database::normalize_kind(&profile.kind) {
        "postgres" => {
            let c = if let Some(ssh_id) = &profile.ssh_session_config_id {
                let (ssh_config, resolved) = resolve_ssh_tunnel(state, ssh_id)?;
                postgres::connect_via_ssh(
                    &ssh_config,
                    resolved,
                    &profile.host,
                    profile.port,
                    &profile.username,
                    &db_pass,
                    database,
                    state.clone(),
                )
                .await?
            } else {
                postgres::connect_direct(
                    &profile.host,
                    profile.port,
                    &profile.username,
                    &db_pass,
                    database,
                )
                .await?
            };
            Ok(DbConnHandle::Postgres(Arc::new(c)))
        }
        _ => {
            let c = if let Some(ssh_id) = &profile.ssh_session_config_id {
                let (ssh_config, resolved) = resolve_ssh_tunnel(state, ssh_id)?;
                mysql::connect_via_ssh(
                    &ssh_config,
                    resolved,
                    &profile.host,
                    profile.port,
                    &profile.username,
                    &db_pass,
                    database,
                    state.clone(),
                )
                .await?
            } else {
                mysql::connect_direct(
                    &profile.host,
                    profile.port,
                    &profile.username,
                    &db_pass,
                    database,
                )
                .await?
            };
            Ok(DbConnHandle::MySql(Arc::new(c)))
        }
    }
}

/// 客户端直连：目标与凭据来自工具参数，不经过 profile 与 vault（密码不落盘），
/// 不支持 SSH 隧道。exec_sql / export_sql / source_sql 的 client 模式共用。
pub async fn connect_direct(
    kind: &str,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    database: Option<&str>,
) -> AppResult<DbConnHandle> {
    match crate::database::normalize_kind(kind) {
        "postgres" => Ok(DbConnHandle::Postgres(Arc::new(
            postgres::connect_direct(host, port, username, password, database).await?,
        ))),
        _ => Ok(DbConnHandle::MySql(Arc::new(
            mysql::connect_direct(host, port, username, password, database).await?,
        ))),
    }
}

/// 解析 SSH 隧道所需的会话配置与凭据（connect_profile 用）。
fn resolve_ssh_tunnel(
    state: &AppState,
    ssh_id: &str,
) -> AppResult<(Session, crate::ssh::session::ResolvedCredential)> {
    let ssh_config = {
        let conn = state.conn()?;
        get_session(&conn, ssh_id)?
            .ok_or_else(|| AppError::NotFound(format!("SSH 会话 {ssh_id} 不存在")))?
    };
    let resolved = {
        let vault = {
            let guard = state.vault_read()?;
            guard
                .as_ref()
                .ok_or_else(|| AppError::Auth("保险库未解锁".into()))?
                .clone()
        };
        let conn = state.conn()?;
        crate::ssh::session::resolve_credential(&ssh_config, &vault, &conn)?
    };
    Ok((ssh_config, resolved))
}

/// 在调用方指定的数据库服务器上执行 SQL（MCP 客户端直连模式）。
///
/// 与 [`exec_sql_with_profile`] 的区别：host/port/username/密码直接由调用方在工具
/// 参数中传入，不经过 DB profile 与 vault 解析；密码仅本次连接使用，不缓存、不落
/// 日志、不写入任何配置文件。`kind` 指定方言（`mysql` / `postgres`，默认 mysql）。
///
/// 不支持 SSH 隧道（如需要可后续扩展 sshHost/sshPort 等可选参数）。`database` 为
/// 可选：传则作为默认库连接，不传则不指定默认库（SQL 里可带限定名）。
#[allow(clippy::too_many_arguments)]
pub async fn exec_sql_direct(
    kind: &str,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    database: Option<&str>,
    sql: &str,
    limit: u32,
) -> AppResult<String> {
    if sql.trim().is_empty() {
        return Err(AppError::InvalidInput("sql 不能为空".into()));
    }
    if password.is_empty() {
        return Err(AppError::Auth("password 不能为空".into()));
    }
    // SQL 全文可能含敏感数据（INSERT/UPDATE 的明文值），日志只记前 200 字符。
    log::info!(
        "[mcp] exec_sql（直连）开始：{}@{}:{}/{}, SQL: {}",
        username,
        host,
        port,
        database.unwrap_or(""),
        truncate_log(sql, 200)
    );

    // 直连（不走 SSH 隧道，见 connect_direct）。
    let conn_obj = connect_direct(kind, host, port, username, password, database).await?;

    // USE 语句拦截（同 exec_sql_with_profile）。
    if let Some(use_db) = crate::database::mysql::parse_use_statement(sql) {
        let res = conn_obj.use_database(use_db.as_deref()).await;
        conn_obj.close().await;
        return match res {
            Ok(()) => Ok(match use_db {
                Some(db) => format!("已切换到数据库 `{db}`（本次连接）"),
                None => "USE 语句缺少库名".into(),
            }),
            Err(e) => Err(e),
        };
    }

    // 超时兜底（同 exec_sql_with_profile）。
    let res = match timeout(SQL_EXEC_TIMEOUT, conn_obj.execute(sql, limit)).await {
        Ok(r) => r,
        Err(_) => Err(AppError::Storage(format!(
            "SQL 执行超过 {} 秒已中止，请缩小查询范围或分批执行",
            SQL_EXEC_TIMEOUT.as_secs()
        ))),
    };
    conn_obj.close().await;

    let qr = res?;
    Ok(format_query_result(&qr))
}

// ===========================================================================
// SQL 文件导出（export_sql）/ 执行（source_sql）
// ===========================================================================

/// export_sql 的最长耗时。
pub const EXPORT_TIMEOUT: Duration = Duration::from_secs(600);
/// source_sql 的默认 / 最长耗时（秒；工具参数 timeoutSeconds 可调）。
pub const DEFAULT_SOURCE_TIMEOUT_SECS: u64 = 600;
pub const MAX_SOURCE_TIMEOUT_SECS: u64 = 3600;

/// 本次工具调用的数据库来源（export_sql / source_sql 用）：bound / multi 模式解析出的
/// 本地 profile，或 client 模式的直连参数。
pub struct DbSource {
    /// 展示标签（确认卡片 / 文件头的「来源」）。
    pub label: String,
    /// 默认库（覆盖 profile 的默认库；client 模式即工具参数 database）。
    pub database: Option<String>,
    pub how: DbHow,
}

/// 连接方式。
pub enum DbHow {
    /// 本地 DB profile（bound / multi 模式）。
    Profile { profile_id: String },
    /// 客户端直连参数（client 模式）。
    Direct {
        kind: String,
        host: String,
        port: u16,
        username: String,
        password: String,
    },
}

impl DbSource {
    /// 建立连接（见 [`connect_profile`] / [`connect_direct`]）。
    pub async fn connect(&self, state: &AppState) -> AppResult<DbConnHandle> {
        match &self.how {
            DbHow::Profile { profile_id } => {
                let profile = find_profile_by_id(state, profile_id)?;
                connect_profile(state, &profile, self.database.as_deref()).await
            }
            DbHow::Direct {
                kind,
                host,
                port,
                username,
                password,
            } => {
                connect_direct(
                    kind,
                    host,
                    *port,
                    username,
                    password,
                    self.database.as_deref(),
                )
                .await
            }
        }
    }
}

/// export_sql：把表（单表 / 多表 / 整库）或查询结果导出为 X-Term 所在主机的本地 SQL 文件，
/// 返回给模型看的摘要。引擎见 [`sqlfile::export_to_file`]。
///
/// 超时后不直接丢弃 future：先取消再等它自己收尾（删除不完整的文件、读库任务
/// 停止），避免留下半截文件。
pub async fn export_sql(
    state: &AppState,
    source: &DbSource,
    spec: &sqlfile::ExportSpec,
    all_tables: bool,
    local_path: &str,
) -> AppResult<String> {
    if all_tables {
        if spec.table.is_some() || spec.tables.is_some() || spec.sql.is_some() {
            return Err(AppError::InvalidInput(
                "allTables 不能与 table / tables / sql 同时使用".into(),
            ));
        }
        if spec.filter.as_deref().map(str::trim).is_some_and(|s| !s.is_empty()) {
            return Err(AppError::InvalidInput(
                "整库导出（allTables）不支持过滤条件（where），单表导出才支持".into(),
            ));
        }
    }
    let conn = source.connect(state).await?;
    let mut effective_spec = spec.clone();
    if all_tables {
        let all = match conn.list_tables(source.database.as_deref()).await {
            Ok(list) => list,
            Err(e) => {
                conn.close().await;
                return Err(e);
            }
        };
        if all.is_empty() {
            conn.close().await;
            return Err(AppError::InvalidInput(
                "当前数据库下没有可导出的表或视图".into(),
            ));
        }
        effective_spec.tables = Some(all);
    }
    let cancel = sqlfile::CancelOnDrop::default();
    let finished = {
        let export = sqlfile::export_to_file(
            &conn,
            &source.label,
            &effective_spec,
            local_path,
            &cancel.0,
            |_| {},
        );
        tokio::pin!(export);
        match tokio::time::timeout(EXPORT_TIMEOUT, &mut export).await {
            Ok(r) => Some(r),
            Err(_) => {
                cancel.0.cancel();
                let _ = tokio::time::timeout(Duration::from_secs(10), &mut export).await;
                None
            }
        }
        // export 在块末被丢弃：之后才轮到 conn.close()。
    };
    conn.close().await;
    let summary = match finished {
        Some(r) => r?,
        None => {
            return Err(AppError::Storage(format!(
                "导出超过 {} 秒已停止，不完整的文件已删除：请用 where 分批导出，或改用 SQL 控制台",
                EXPORT_TIMEOUT.as_secs()
            )));
        }
    };
    Ok(format!(
        "已导出{}到 {local_path}：{} 行，{}，耗时 {}。{}",
        summary.object,
        thousands(summary.rows),
        sqlfile::human_bytes(summary.bytes),
        elapsed_text(summary.elapsed_ms),
        "可用 source_sql 把它导入另一个连接（跨方言时建表语句需要你改写）。"
    ))
}

/// source_sql：执行 X-Term 所在主机上的本地 SQL 文件，返回给模型看的摘要。引擎见
/// [`sqlfile::source`]（同一条独占连接、首错即停、不回滚）。
pub async fn source_sql(
    state: &AppState,
    source: &DbSource,
    local_path: &str,
    limit: Duration,
) -> AppResult<String> {
    let conn = source.connect(state).await?;
    let kind = conn.kind().to_string();
    let path = local_path.to_string();
    // 读文件 + 切分（可能上百 MB）放阻塞线程池。
    let stmts = tokio::task::spawn_blocking(move || -> AppResult<Vec<ScriptStatement>> {
        let file = sqlfile::read_sql_script(&path)?;
        Ok(sqlfile::split_script(&file.text, &kind))
    })
    .await
    .map_err(|e| AppError::Storage(format!("读取 SQL 文件任务失败: {e}")))??;
    if stmts.is_empty() {
        conn.close().await;
        return Err(AppError::InvalidInput(format!(
            "SQL 文件 `{local_path}` 里没有可执行的语句"
        )));
    }

    let started = std::time::Instant::now();
    let total = stmts.len();
    let done = Arc::new(AtomicUsize::new(0));
    let affected = Arc::new(AtomicU64::new(0));
    let cancel = sqlfile::CancelOnDrop::default();
    let (d, a) = (Arc::clone(&done), Arc::clone(&affected));
    // run 必须在 conn.close() **之前**丢弃：超时后它可能还攥着那条独占连接（在途的
    // 长语句一时半会儿结束不了），而 pool.close() 会一直等连接归还——future 不再
    // 被轮询，连接就永远不会归还，整个工具调用挂死。
    let finished = {
        let run = sqlfile::source(&conn, &stmts, &cancel.0, move |x, y| {
            d.store(x, Ordering::Relaxed);
            a.store(y, Ordering::Relaxed);
        });
        tokio::pin!(run);
        match tokio::time::timeout(limit, &mut run).await {
            Ok(r) => Some(r),
            Err(_) => {
                // 不直接丢弃：取消后给在途的那条语句最多 30 秒收尾（后续语句不再执行）。
                cancel.0.cancel();
                let _ = tokio::time::timeout(Duration::from_secs(30), &mut run).await;
                None
            }
        }
    };
    conn.close().await;
    let outcome = match finished {
        Some(r) => r?,
        None => {
            return Err(AppError::Storage(format!(
                "执行 SQL 文件超过 {} 秒已停止：已执行 {}/{} 条语句，影响 {} 行（未回滚）。\
                 可调大 timeoutSeconds；大文件请改用 SQL 控制台执行",
                limit.as_secs(),
                done.load(Ordering::Relaxed),
                total,
                thousands(affected.load(Ordering::Relaxed))
            )));
        }
    };
    Ok(render_source_outcome(
        &outcome,
        local_path,
        started.elapsed().as_millis() as u64,
    ))
}

/// source 的结果摘要（给模型看）。
fn render_source_outcome(o: &sqlfile::SourceOutcome, local_path: &str, elapsed_ms: u64) -> String {
    let head = format!("已执行 {local_path}：共 {} 条语句，", o.statement_count);
    let tail = format!("耗时 {}。", elapsed_text(elapsed_ms));
    if o.success() {
        format!("{head}全部成功，影响 {} 行。{tail}", thousands(o.affected))
    } else if let Some(f) = &o.failure {
        format!(
            "{head}第 {} 条（第 {} 行）执行失败，已停止：{}\n\
             此前 {} 条已执行（影响 {} 行），**不会回滚**。\n\
             失败的语句：{}",
            f.index + 1,
            f.line,
            f.message,
            f.index,
            thousands(o.affected),
            f.preview
        )
    } else {
        format!(
            "{head}已停止：执行了 {} 条，影响 {} 行，未回滚。",
            o.executed,
            thousands(o.affected)
        )
    }
}

/// 千分位分隔（`1234567` → `1,234,567`）。
fn thousands(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(*b as char);
    }
    out
}

/// 耗时的人读形式（`320 ms` / `12.4 s`）。
fn elapsed_text(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} s", ms as f64 / 1000.0)
    }
}

// ===========================================================================
// 辅助
// ===========================================================================

use crate::utils::{format_query_result, strip_ansi};

/// 解析工具参数中 `sessionName` 字段（exec_ssh 用）。
pub fn arg_session_name(args: &Value) -> AppResult<String> {
    args.get("sessionName")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .ok_or_else(|| AppError::InvalidInput("缺少 sessionName 参数".into()))
}

/// 解析工具参数中 `profileName` 字段（exec_sql 用）。
pub fn arg_profile_name(args: &Value) -> AppResult<String> {
    args.get("profileName")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .ok_or_else(|| AppError::InvalidInput("缺少 profileName 参数".into()))
}

/// 从工具参数取可选的 timeoutSeconds（默认 30s，钳制 1..=300s）。
///
/// exec_ssh / bastion_session_exec 的单命令执行超时；长耗时命令（软件包升级、
/// 大文件统计等）由调用方显式调大，防默认 30s 截断。
pub fn arg_timeout_seconds(args: &Value) -> Duration {
    let secs = args
        .get("timeoutSeconds")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_EXEC_TIMEOUT_SECS)
        .clamp(1, MAX_EXEC_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// 解析工具参数中 `command` 字段（exec_ssh 用）。
pub fn arg_command(args: &Value) -> AppResult<String> {
    args.get("command")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .ok_or_else(|| AppError::InvalidInput("缺少 command 参数".into()))
}

/// 解析工具参数中 `sql` 字段（exec_sql 用）。
pub fn arg_sql(args: &Value) -> AppResult<String> {
    args.get("sql")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .ok_or_else(|| AppError::InvalidInput("缺少 sql 参数".into()))
}

/// 解析工具参数中 `limit` 字段（exec_sql 用，默认 100）。
///
/// 必须钳制：MCP 客户端可传任意大值，执行层按 limit 预分配行缓冲，
/// 无上限时一次调用就能把进程 abort 掉（见 `database::MAX_QUERY_ROWS`）。
pub fn arg_limit(args: &Value) -> u32 {
    crate::database::clamp_limit(args.get("limit").and_then(Value::as_u64))
}

/// 解析 export_sql 的参数（table / sql / insertInto / where / withDdl / withData）。
/// 语义校验（二选一、只读、标识符）交给 `sqlfile::ExportSpec` 的计划阶段。
pub fn arg_export_spec(args: &Value) -> sqlfile::ExportSpec {
    let text = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let tables = args.get("tables").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    });
    sqlfile::ExportSpec {
        table: text("table"),
        tables,
        sql: text("sql"),
        insert_into: text("insertInto"),
        filter: text("where"),
        with_ddl: arg_bool(args, "withDdl", true),
        drop_table: arg_bool(args, "dropTable", true),
        with_data: arg_bool(args, "withData", true),
    }
}

/// export_sql 的 `allTables` 开关（默认 false；为 true 时导出当前库下全部表与视图）。
pub fn arg_all_tables(args: &Value) -> bool {
    arg_bool(args, "allTables", false)
}

/// 可选布尔参数：缺省取 `default`；兼容模型把布尔写成字符串（`"true"` / `"false"`）。
pub fn arg_bool(args: &Value, key: &str, default: bool) -> bool {
    match args.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) if s.eq_ignore_ascii_case("true") => true,
        Some(Value::String(s)) if s.eq_ignore_ascii_case("false") => false,
        _ => default,
    }
}

/// source_sql 的 `timeoutSeconds`（默认 600，钳制到 1..=3600）。
pub fn arg_source_timeout(args: &Value) -> Duration {
    let secs = args
        .get("timeoutSeconds")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_SOURCE_TIMEOUT_SECS)
        .clamp(1, MAX_SOURCE_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

// --- 客户端直连模式参数解析（host/port/username/password/database） ---

/// 解析工具参数中 `host` 字段（直连模式用，必填）。
pub fn arg_host(args: &Value) -> AppResult<String> {
    args.get("host")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::InvalidInput("缺少 host 参数（直连模式需指定目标服务器）".into()))
}

/// 解析工具参数中 `port` 字段（SSH 直连模式用，省略默认 22）。
pub fn arg_port(args: &Value) -> AppResult<u16> {
    arg_port_with_default(args, 22)
}

/// 与 [`arg_port`] 相同，但省略时使用调用方给定的缺省值（DB 直连模式
/// 按方言取 3306/5432，不能沿用 SSH 语义的 22）。
pub fn arg_port_with_default(args: &Value, default: u16) -> AppResult<u16> {
    match args.get("port") {
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=65535).contains(n))
            .map(|n| n as u16)
            .ok_or_else(|| AppError::InvalidInput("port 参数无效（需为 1-65535 的整数）".into())),
        None => Ok(default),
    }
}

/// 解析工具参数中 `username` 字段（直连模式用，必填）。
pub fn arg_username(args: &Value) -> AppResult<String> {
    args.get("username")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::InvalidInput("缺少 username 参数".into()))
}

/// 解析工具参数中 `password` 字段（直连模式用，必填；仅本次调用使用）。
pub fn arg_password(args: &Value) -> AppResult<String> {
    args.get("password")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::InvalidInput("缺少 password 参数".into()))
}

/// 解析工具参数中可选的 `database` 字段（DB 直连用；空/缺省返回 None）。
pub fn arg_database(args: &Value) -> Option<String> {
    args.get("database")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

/// 解析工具参数中 `dbKind` 字段（exec_sql 直连模式用，默认 mysql）。
///
/// 传 postgres/postgresql/pg 归一化为 postgres，其余按 mysql 处理。
pub fn arg_db_kind(args: &Value) -> String {
    let raw = args
        .get("dbKind")
        .and_then(Value::as_str)
        .unwrap_or("mysql");
    crate::database::normalize_kind(raw).to_string()
}

// ===========================================================================
// 文件操作（list_files / upload_file / download_file）
// ===========================================================================
//
// 三个文件级 MCP 工具的底层实现。与 exec_ssh 同样采用"短连接"语义：
// connect_direct → open_sftp → 单次操作 → disconnect，不复用前端长连接 SFTP。
//
// 文件数据采用"本地路径往返"语义：
// - upload_file：AI 传 localPath（本机已存在的文件）→ 上传到远端 remotePath。
// - download_file：远端 remotePath → 下载到本机 localPath，返回本地路径。
// AI 可配合 exec_ssh 先把内容写到本地（如 `cat > /tmp/x`），再上传；避免 base64
// 编码大文件膨胀 context。

/// 日志截断：命令/SQL 等用户输入可能很长且含敏感内容，日志只保留前 `max` 字符。
pub(crate) fn truncate_log(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max).collect();
        format!("{}…", head)
    }
}

/// 解析工具参数中 `path` 字段（list_files 用，必填）。
pub fn arg_path(args: &Value) -> AppResult<String> {
    args.get("path")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::InvalidInput("缺少 path 参数".into()))
}

/// 解析工具参数中 `localPath` 字段（upload/download 用，必填）。
pub fn arg_local_path(args: &Value) -> AppResult<String> {
    args.get("localPath")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::InvalidInput("缺少 localPath 参数".into()))
}

/// 解析工具参数中 `remotePath` 字段（upload/download 用，必填）。
pub fn arg_remote_path(args: &Value) -> AppResult<String> {
    args.get("remotePath")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::InvalidInput("缺少 remotePath 参数".into()))
}

/// 共用的"解析凭据 → 建连 → 打开 SFTP → 操作 → 断开"实现，返回 SFTP 后端句柄。
///
/// 与 [`exec_ssh_with_config`] 一致的凭据解析流程，但在拿到 SSH Handle 后调用
/// [`open_sftp`] 而非 `channel.exec`。返回 `(FileBackend, Handle)`，调用方
/// 完成操作后用 handle 断开连接。
async fn open_sftp_for_config(
    state: &AppState,
    session_config: Session,
) -> AppResult<(
    std::sync::Arc<dyn FileBackend>,
    russh::client::Handle<crate::ssh::client::ClientHandler>,
)> {
    let resolved = {
        let vault = {
            let guard = state.vault_read()?;
            guard
                .as_ref()
                .ok_or_else(|| AppError::Auth("保险库未解锁".into()))?
                .clone()
        };
        let conn = state.conn()?;
        crate::ssh::session::resolve_credential(&session_config, &vault, &conn)?
    };

    let handle = crate::ssh::client::connect_direct(
        &session_config.host,
        session_config.port,
        &session_config.username,
        &session_config.id,
        resolved.auth_method,
        state.clone(),
    )
    .await?;

    let sftp = open_sftp(&handle).await?;
    Ok((std::sync::Arc::new(sftp), handle))
}

/// 在指定（按 id 查到的）SSH 会话对应的服务器上列举目录（MCP 绑定模式）。
///
/// 返回 JSON 序列化的 `Vec<FileEntry>`（字段：name / isDir / size / modified）。
pub async fn list_files_by_id(state: &AppState, session_id: &str, path: &str) -> AppResult<String> {
    let session_config = find_session_by_id(state, session_id)?;
    let run = async {
        let (backend, handle) = open_sftp_for_config(state, session_config).await?;
        let entries = backend.list_dir(path).await?;
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "bye", "en")
            .await;
        Ok::<_, AppError>(entries)
    };
    let entries = match timeout(SFTP_OP_TIMEOUT, run).await {
        Ok(Ok(e)) => e,
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err(AppError::Ssh("list_files 执行超时".into())),
    };
    serde_json::to_string(&entries)
        .map_err(|e| AppError::Storage(format!("序列化目录列表失败: {}", e)))
}

/// 在调用方指定的服务器上列举目录（MCP 客户端直连模式）。
pub async fn list_files_direct(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    path: &str,
    state: AppState,
) -> AppResult<String> {
    if password.is_empty() {
        return Err(AppError::Auth("password 不能为空".into()));
    }
    log::info!(
        "[mcp] list_files（直连）开始：{}@{}:{} {}",
        username,
        host,
        port,
        path
    );
    let run = async {
        let handle = crate::ssh::client::connect_direct(
            host,
            port,
            username,
            "direct",
            AuthMethod::password(password.to_string()),
            state,
        )
        .await?;
        let sftp = open_sftp(&handle).await?;
        let backend: std::sync::Arc<dyn FileBackend> = std::sync::Arc::new(sftp);
        let entries = backend.list_dir(path).await?;
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "bye", "en")
            .await;
        Ok::<_, AppError>(entries)
    };
    let entries = match timeout(SFTP_OP_TIMEOUT, run).await {
        Ok(Ok(e)) => e,
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err(AppError::Ssh("list_files 执行超时".into())),
    };
    serde_json::to_string(&entries)
        .map_err(|e| AppError::Storage(format!("序列化目录列表失败: {}", e)))
}

/// 下载到本机前的写入路径安全校验（File MCP 与堡垒机下载共用）。
///
/// MCP 文件传输的 `localPath` **有意不做目录沙箱**（功能刚需：外部客户端要把
/// 本机任意文件上传到 S3/SFTP，或把远端文件拉到本机任意位置），安全边界默认由
/// "强制人工确认"承担（「完全访问」运行模式下用户显式放弃该确认）。但下载方向
/// 额外禁止写入 X-Term 自身的配置/数据目录
/// （settings.json、master.key、known_hosts 等所在），防止覆盖应用自身文件。
pub(crate) fn ensure_local_write_allowed(state: &AppState, local: &Path) -> AppResult<()> {
    // 调用方已校验父目录存在；canonicalize 消除相对路径 / `..` 的绕过。
    let parent = local
        .parent()
        .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
        .unwrap_or_default();
    let protected: [PathBuf; 2] = [
        std::fs::canonicalize(state.settings_path.as_path())
            .unwrap_or_else(|_| state.settings_path.as_path().to_path_buf()),
        std::fs::canonicalize(state.data_dir.as_path())
            .unwrap_or_else(|_| state.data_dir.as_path().to_path_buf()),
    ];
    if protected.iter().any(|d| parent.starts_with(d)) {
        return Err(AppError::InvalidInput(format!(
            "拒绝写入 X-Term 配置目录: `{}`（禁止把文件下载到应用自身数据目录）",
            local.display()
        )));
    }
    Ok(())
}

/// 在指定（按 id 查到的）SSH 会话对应的服务器上上传文件（MCP 绑定模式）。
///
/// `local_path` 必须是 X-Term 所在主机的本地路径；`remote_path` 为远端目标。
/// 进度回调为空操作（MCP 工具不向客户端推送进度事件，与 exec_ssh 一致）。
pub async fn upload_file_by_id(
    state: &AppState,
    session_id: &str,
    local_path: &str,
    remote_path: &str,
) -> AppResult<String> {
    let session_config = find_session_by_id(state, session_id)?;
    let local = PathBuf::from(local_path);
    if !local.exists() {
        return Err(AppError::InvalidInput(format!(
            "本地文件 `{}` 不存在",
            local_path
        )));
    }
    let run = async {
        let (backend, handle) = open_sftp_for_config(state, session_config).await?;
        let noop: crate::file_backend::ProgressCb = std::sync::Arc::new(|_, _| {});
        backend.upload(&local, remote_path, noop).await?;
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "bye", "en")
            .await;
        Ok::<_, AppError>(())
    };
    match timeout(SFTP_OP_TIMEOUT, run).await {
        Ok(Ok(())) => Ok(format!("已上传 {} → {}", local_path, remote_path)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(AppError::Ssh("upload_file 执行超时".into())),
    }
}

/// 在调用方指定的服务器上上传文件（MCP 客户端直连模式）。
pub async fn upload_file_direct(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    local_path: &str,
    remote_path: &str,
    state: AppState,
) -> AppResult<String> {
    if password.is_empty() {
        return Err(AppError::Auth("password 不能为空".into()));
    }
    let local = PathBuf::from(local_path);
    if !local.exists() {
        return Err(AppError::InvalidInput(format!(
            "本地文件 `{}` 不存在",
            local_path
        )));
    }
    log::info!(
        "[mcp] upload_file（直连）开始：{}@{}:{} {} → {}",
        username,
        host,
        port,
        local_path,
        remote_path
    );
    let run = async {
        let handle = crate::ssh::client::connect_direct(
            host,
            port,
            username,
            "direct",
            AuthMethod::password(password.to_string()),
            state,
        )
        .await?;
        let sftp = open_sftp(&handle).await?;
        let backend: std::sync::Arc<dyn FileBackend> = std::sync::Arc::new(sftp);
        let noop: crate::file_backend::ProgressCb = std::sync::Arc::new(|_, _| {});
        backend.upload(&local, remote_path, noop).await?;
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "bye", "en")
            .await;
        Ok::<_, AppError>(())
    };
    match timeout(SFTP_OP_TIMEOUT, run).await {
        Ok(Ok(())) => Ok(format!("已上传 {} → {}", local_path, remote_path)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(AppError::Ssh("upload_file 执行超时".into())),
    }
}

/// 在指定（按 id 查到的）SSH 会话对应的服务器上下载文件（MCP 绑定模式）。
///
/// 下载到 X-Term 所在主机的 `local_path`，返回该本地路径。
pub async fn download_file_by_id(
    state: &AppState,
    session_id: &str,
    remote_path: &str,
    local_path: &str,
) -> AppResult<String> {
    let session_config = find_session_by_id(state, session_id)?;
    let local = PathBuf::from(local_path);
    if let Some(parent) = local.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            return Err(AppError::InvalidInput(format!(
                "本地目标目录 `{}` 不存在",
                parent.display()
            )));
        }
    }
    // 禁止下载到 X-Term 自身配置/数据目录（见 ensure_local_write_allowed 说明）。
    ensure_local_write_allowed(state, &local)?;
    let run = async {
        let (backend, handle) = open_sftp_for_config(state, session_config).await?;
        let noop: crate::file_backend::ProgressCb = std::sync::Arc::new(|_, _| {});
        backend.download(remote_path, &local, noop).await?;
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "bye", "en")
            .await;
        Ok::<_, AppError>(())
    };
    match timeout(SFTP_OP_TIMEOUT, run).await {
        Ok(Ok(())) => Ok(format!("已下载 {} → {}", remote_path, local_path)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(AppError::Ssh("download_file 执行超时".into())),
    }
}

/// 在调用方指定的服务器上下载文件（MCP 客户端直连模式）。
pub async fn download_file_direct(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    remote_path: &str,
    local_path: &str,
    state: AppState,
) -> AppResult<String> {
    if password.is_empty() {
        return Err(AppError::Auth("password 不能为空".into()));
    }
    let local = PathBuf::from(local_path);
    if let Some(parent) = local.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            return Err(AppError::InvalidInput(format!(
                "本地目标目录 `{}` 不存在",
                parent.display()
            )));
        }
    }
    // 禁止下载到 X-Term 自身配置/数据目录（见 ensure_local_write_allowed 说明）。
    ensure_local_write_allowed(&state, &local)?;
    log::info!(
        "[mcp] download_file（直连）开始：{}@{}:{} {} → {}",
        username,
        host,
        port,
        remote_path,
        local_path
    );
    let run = async {
        let handle = crate::ssh::client::connect_direct(
            host,
            port,
            username,
            "direct",
            AuthMethod::password(password.to_string()),
            state,
        )
        .await?;
        let sftp = open_sftp(&handle).await?;
        let backend: std::sync::Arc<dyn FileBackend> = std::sync::Arc::new(sftp);
        let noop: crate::file_backend::ProgressCb = std::sync::Arc::new(|_, _| {});
        backend.download(remote_path, &local, noop).await?;
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "bye", "en")
            .await;
        Ok::<_, AppError>(())
    };
    match timeout(SFTP_OP_TIMEOUT, run).await {
        Ok(Ok(())) => Ok(format!("已下载 {} → {}", remote_path, local_path)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(AppError::Ssh("download_file 执行超时".into())),
    }
}

// ===========================================================================
// 文件操作（File MCP · 文件账号）：list_files / upload_file / download_file
// ===========================================================================
//
// 与 SSH kind 的文件工具并列，底层走绑定的文件账号（S3 / FTP / FTPS / SMB / NFS，
// 仅 bound 模式）。与 SSH 短连接同样的范式：每次调用读配置 → 解析凭据 → 建立
// 连接 → 操作 → 关闭，不复用文件页里的长连接。

/// 按 id 查 FileAccount；不存在则报错。
fn find_file_account_by_id(state: &AppState, id: &str) -> AppResult<FileAccount> {
    let conn = state.conn()?;
    get_file_account(&conn, id)?
        .ok_or_else(|| AppError::NotFound(format!("找不到 id 为 `{}` 的文件账号", id)))
}

/// 按 id 查文件账号的展示名（供前端确认浮层标注来源；找不到时返回占位）。
pub fn account_name_by_id(state: &AppState, id: &str) -> String {
    find_file_account_by_id(state, id)
        .map(|a| a.name)
        .unwrap_or_else(|_| "(未知账号)".into())
}

/// 绑定账号的协议（s3 / ftp / ftps / smb / nfs）；账号不存在时返回 None。
///
/// tools/list 据此向模型说明该协议下的路径写法。
pub fn account_kind_by_id(state: &AppState, id: &str) -> Option<String> {
    find_file_account_by_id(state, id).ok().map(|a| a.kind)
}

/// 在后端上执行一次带超时的操作，随后无论操作成功、失败还是超时，都关闭连接。
///
/// FTP / SMB / NFS 是有状态连接，不显式关闭的话 QUIT / 断开共享 / UMOUNT 不会
/// 发出（S3 无长连接，close 是空操作）。收尾带超时并忽略错误：操作结果已经
/// 拿到，收尾失败不应改变它。
///
/// 超时必须只包住操作本身，建连在它之外：若把两者与收尾一起包进外层超时，
/// 超时时整个 future 被丢弃，`close()` 永远走不到——连接就那样被直接丢掉，
/// 远端看不到任何收尾。
async fn run_with_backend<T, F>(
    backend: &Arc<dyn FileBackend>,
    op: F,
    op_timeout: Duration,
    timeout_err: AppError,
) -> AppResult<T>
where
    F: Future<Output = AppResult<T>>,
{
    let result = match timeout(op_timeout, op).await {
        Ok(result) => result,
        Err(_) => Err(timeout_err),
    };
    let _ = timeout(FILE_CLOSE_TIMEOUT, backend.close()).await;
    result
}

/// 在绑定账号（按 id 查到）的存储上列举目录（File MCP 绑定模式）。
///
/// `path` 的写法随协议而异（S3 为对象 key 前缀、FTP 为绝对路径、SMB / NFS 为
/// 相对路径）。返回 JSON 序列化的 `Vec<FileEntry>`。
pub async fn list_files_by_account(
    state: &AppState,
    account_id: &str,
    path: &str,
) -> AppResult<String> {
    let account = find_file_account_by_id(state, account_id)?;
    let backend = create_backend(state, &account).await?;
    let kind = account.kind.to_uppercase();
    let entries = run_with_backend(
        &backend,
        backend.list_dir(path),
        SFTP_OP_TIMEOUT,
        AppError::Storage(format!(
            "list_files({kind}) 执行超时（目录 `{path}`，上限 5 分钟）"
        )),
    )
    .await?;
    serde_json::to_string(&entries)
        .map_err(|e| AppError::Storage(format!("序列化目录列表失败: {}", e)))
}

/// 上传本地文件到绑定账号的存储（File MCP 绑定模式）。
pub async fn upload_file_by_account(
    state: &AppState,
    account_id: &str,
    local_path: &str,
    remote_path: &str,
) -> AppResult<String> {
    let account = find_file_account_by_id(state, account_id)?;
    let local = PathBuf::from(local_path);
    if !local.exists() {
        return Err(AppError::InvalidInput(format!(
            "本地文件 `{local_path}` 不存在"
        )));
    }
    let backend = create_backend(state, &account).await?;
    let kind = account.kind.to_uppercase();
    let noop: crate::file_backend::ProgressCb = std::sync::Arc::new(|_, _| {});
    run_with_backend(
        &backend,
        backend.upload(&local, remote_path, noop),
        SFTP_OP_TIMEOUT,
        // 超时的上传来不及清理，远端可能留下 `<name>.xterm-part`。
        AppError::Storage(format!(
            "upload_file({kind}) 执行超时（`{local_path}` → `{remote_path}`，上限 5 分钟；\
             文件可能过大。远端可能残留同名的 .xterm-part 临时文件）"
        )),
    )
    .await
    .map(|_| format!("已上传 {local_path} → {remote_path}"))
}

/// 从绑定账号的存储下载文件到本地（File MCP 绑定模式）。
pub async fn download_file_by_account(
    state: &AppState,
    account_id: &str,
    remote_path: &str,
    local_path: &str,
) -> AppResult<String> {
    let account = find_file_account_by_id(state, account_id)?;
    let local = PathBuf::from(local_path);
    if let Some(parent) = local.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            return Err(AppError::InvalidInput(format!(
                "本地目标目录 `{}` 不存在",
                parent.display()
            )));
        }
    }
    // 禁止下载到 X-Term 自身配置/数据目录（见 ensure_local_write_allowed 说明）。
    ensure_local_write_allowed(state, &local)?;
    let backend = create_backend(state, &account).await?;
    let kind = account.kind.to_uppercase();
    let noop: crate::file_backend::ProgressCb = std::sync::Arc::new(|_, _| {});
    run_with_backend(
        &backend,
        backend.download(remote_path, &local, noop),
        SFTP_OP_TIMEOUT,
        AppError::Storage(format!(
            "download_file({kind}) 执行超时（`{remote_path}` → `{local_path}`，上限 5 分钟；\
             文件可能过大。目标位置原有的文件未改动，旁边可能残留 .xterm-part 临时文件）"
        )),
    )
    .await
    .map(|_| format!("已下载 {remote_path} → {local_path}"))
}

/// File MCP 的 `list_files` 路径参数：允许空串。
///
/// 根目录按工具描述就是空串（S3 bucket 根 / SMB 共享根 / NFS 导出根）；
/// [`arg_path`] 把空串当成"缺少参数"，模型照着描述调用会直接报错。
pub fn arg_path_allow_empty(args: &Value) -> AppResult<String> {
    args.get("path")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| AppError::InvalidInput("缺少 path 参数".into()))
}


#[cfg(test)]
mod tests {
    use super::*;

    const S: &str = "__XTERM_DONE_abcd__";

    /// File MCP 的收尾：操作无论成败都关闭后端连接。
    ///
    /// FTP / SMB / NFS 是有状态连接，不关闭的话 QUIT / 断开共享 / UMOUNT 不会发出。
    #[tokio::test]
    async fn file_backend_closed_after_op_regardless_of_result() {
        use std::path::Path;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use async_trait::async_trait;

        use crate::file_backend::{FileEntry, FileMeta, ProgressCb};

        /// 记录 close 次数、list_dir 可控失败的假后端。
        struct FakeBackend {
            closed: Arc<AtomicUsize>,
            fail: bool,
            hang: bool,
        }

        /// 测试桩不会走到的接口。
        fn unused<T>() -> AppResult<T> {
            Err(AppError::InvalidInput("测试桩未实现".into()))
        }

        #[async_trait]
        impl FileBackend for FakeBackend {
            async fn list_dir(&self, _path: &str) -> AppResult<Vec<FileEntry>> {
                if self.hang {
                    // 永不完成：模拟卡死的传输。
                    return std::future::pending().await;
                }
                if self.fail {
                    Err(AppError::Storage("boom".into()))
                } else {
                    Ok(Vec::new())
                }
            }
            async fn stat(&self, _path: &str) -> AppResult<FileMeta> {
                unused()
            }
            async fn download(
                &self,
                _remote: &str,
                _local_path: &Path,
                _progress: ProgressCb,
            ) -> AppResult<()> {
                unused()
            }
            async fn upload(
                &self,
                _local_path: &Path,
                _remote: &str,
                _progress: ProgressCb,
            ) -> AppResult<()> {
                unused()
            }
            async fn rename(&self, _oldpath: &str, _newpath: &str) -> AppResult<()> {
                unused()
            }
            async fn mkdir(&self, _path: &str) -> AppResult<()> {
                unused()
            }
            async fn remove_file(&self, _path: &str) -> AppResult<()> {
                unused()
            }
            async fn remove_dir(&self, _path: &str) -> AppResult<()> {
                unused()
            }
            async fn close(&self) -> AppResult<()> {
                self.closed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let timeout_err = || AppError::Storage("op timed out".into());
        let fast = Duration::from_millis(50);

        let closed = Arc::new(AtomicUsize::new(0));
        let ok: Arc<dyn FileBackend> = Arc::new(FakeBackend {
            closed: Arc::clone(&closed),
            fail: false,
            hang: false,
        });
        assert!(
            run_with_backend(&ok, ok.list_dir("dir"), fast, timeout_err())
                .await
                .unwrap()
                .is_empty()
        );

        let failing: Arc<dyn FileBackend> = Arc::new(FakeBackend {
            closed: Arc::clone(&closed),
            fail: true,
            hang: false,
        });
        let err = run_with_backend(&failing, failing.list_dir("dir"), fast, timeout_err())
            .await
            .unwrap_err();

        // 操作卡死超时：操作 future 被丢弃，连接仍然要关——否则 FTP / SMB / NFS
        // 的连接就被直接扔掉了，远端看不到 QUIT / 断开共享 / UMOUNT。
        let hung: Arc<dyn FileBackend> = Arc::new(FakeBackend {
            closed: Arc::clone(&closed),
            fail: false,
            hang: true,
        });
        let timeout = run_with_backend(&hung, hung.list_dir("dir"), fast, timeout_err())
            .await
            .unwrap_err();

        // 三次调用各关闭一次；失败的那次返回原始错误，不被收尾覆盖。
        assert_eq!(closed.load(Ordering::SeqCst), 3);
        assert!(err.to_string().contains("boom"));
        assert!(timeout.to_string().contains("timed out"));
    }

    /// File MCP 的 list_files：根目录按工具描述传空串，不能当成缺少参数。
    #[test]
    fn file_mcp_list_files_accepts_empty_root() {
        assert_eq!(arg_path_allow_empty(&serde_json::json!({ "path": "" })).unwrap(), "");
        assert_eq!(arg_path_allow_empty(&serde_json::json!({ "path": "logs/" })).unwrap(), "logs/");
        assert!(arg_path_allow_empty(&serde_json::json!({})).is_err());
        assert!(arg_path_allow_empty(&serde_json::json!({ "path": 1 })).is_err());
    }

    /// 重名展示名去重：唯一名保持原名；重名组按 id 字典序加 #k，编号稳定。
    #[test]
    fn disambiguate_display_names_dedupes() {
        let entries = vec![
            ("b-id".to_string(), "web".to_string()),
            ("a-id".to_string(), "web".to_string()),
            ("c-id".to_string(), "db".to_string()),
        ];
        // "web" 重名：a-id 排序在前 → #1，b-id → #2；"db" 唯一保持原名。
        assert_eq!(
            disambiguate_display_names(&entries),
            vec!["web#2", "web#1", "db"]
        );
        // 全部唯一：原样。
        let unique = vec![
            ("x".to_string(), "a".to_string()),
            ("y".to_string(), "b".to_string()),
        ];
        assert_eq!(disambiguate_display_names(&unique), vec!["a", "b"]);
    }

    /// target 路由：命中返回对应机器；未命中报错并列出全部可用目标名。
    #[test]
    fn multi_resolve_matches_and_reports_available() {
        let machines = vec![
            MultiMachine {
                display_name: "web".into(),
                id: "id-1".into(),
                name: "web".into(),
                host: "1.2.3.4".into(),
                port: 22,
                username: "root".into(),
                tags: None,
            },
            MultiMachine {
                display_name: "db".into(),
                id: "id-2".into(),
                name: "db".into(),
                host: "5.6.7.8".into(),
                port: 22,
                username: "root".into(),
                tags: Some("生产".into()),
            },
        ];
        assert_eq!(multi_resolve(&machines, "db").unwrap().id, "id-2");
        let err = multi_resolve(&machines, "old-web").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("old-web"), "错误应包含非法 target：{msg}");
        assert!(msg.contains("web") && msg.contains("db"), "错误应列出可用目标：{msg}");
    }

    /// 多会话模式 target 路由：命中返回对应连接；未命中报错列出可用目标（文案按
    /// 「数据库连接」措辞，与多机模式的「机器」区分）。
    #[test]
    fn multi_resolve_database_matches_and_reports_available() {
        let databases = vec![
            MultiDatabase {
                display_name: "订单库#1".into(),
                id: "p-a".into(),
                name: "订单库".into(),
                kind: "mysql".into(),
                host: "10.0.0.1".into(),
                port: 3306,
                username: "app".into(),
                database: Some("order".into()),
                group: Some("生产".into()),
                read_only: false,
            },
            MultiDatabase {
                display_name: "订单库#2".into(),
                id: "p-b".into(),
                name: "订单库".into(),
                kind: "postgres".into(),
                host: "10.0.0.2".into(),
                port: 5432,
                username: "app".into(),
                database: None,
                group: None,
                read_only: false,
            },
        ];
        assert_eq!(
            multi_resolve_database(&databases, "订单库#2").unwrap().id,
            "p-b"
        );
        let msg = multi_resolve_database(&databases, "日志库")
            .unwrap_err()
            .to_string();
        assert!(msg.contains("日志库"), "错误应包含非法 target：{msg}");
        assert!(
            msg.contains("订单库#1") && msg.contains("订单库#2"),
            "错误应列出可用目标：{msg}"
        );
        assert!(
            msg.contains("数据库连接列表"),
            "错误应按数据库连接措辞：{msg}"
        );
    }

    /// 常规场景：回显行 + echo 输出行都存在，去掉回显、哨兵行与提示符只留输出。
    #[test]
    fn clean_window_between_echo_and_output() {
        let win = format!("echo hi; echo {S}\nhi\n{S}\n$ ");
        assert_eq!(crate::ai::tools::clean_window(&win, "echo hi", S), "hi\n");
    }

    /// 无回显 shell / 回显不匹配：放弃剥离回显，但去掉哨兵行与提示符。
    #[test]
    fn clean_window_no_echo_shell() {
        let win = format!("line1\nline2\n{S}\n$ ");
        assert_eq!(
            crate::ai::tools::clean_window(&win, "cat x", S),
            "line1\nline2\n"
        );
    }

    /// 输出末尾无换行：哨兵与最后一行输出粘在同一行，截到哨兵之前。
    #[test]
    fn clean_window_inline_sentinel_no_newline() {
        let win = format!("progress{S}\n");
        assert_eq!(
            crate::ai::tools::clean_window(&win, "cat x", S),
            "progress"
        );
    }

    /// 窗口里找不到哨兵：原样返回（调用方按部分输出处理）。
    #[test]
    fn clean_window_missing_sentinel_keeps_window() {
        let win = "nothing here\n";
        assert_eq!(crate::ai::tools::clean_window(win, "cat x", S), win);
    }

    /// 哨兵位于回显行（该行含 `echo SENTINEL` 标记）→ 判定为回显行。
    #[test]
    fn sentinel_in_echo_line_detected() {
        let snap = format!("$ ls; echo {S}\n{S}\n");
        assert!(crate::ai::tools::sentinel_in_echo_line(
            &snap,
            S,
            &format!("echo {S}")
        ));
    }

    /// 快照中唯一哨兵为 echo 实际输出行（回显行已滚出）→ 非回显行。
    #[test]
    fn sentinel_in_echo_line_false_for_output_only() {
        let snap = format!("out1\nout2\n{S}\n$ ");
        assert!(!crate::ai::tools::sentinel_in_echo_line(
            &snap,
            S,
            &format!("echo {S}")
        ));
    }
}
