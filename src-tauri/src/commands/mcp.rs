//! MCP（Model Context Protocol）服务端相关的 Tauri 命令。
//!
//! 两个独立 MCP 实例：
//! - SSH MCP（`kind="ssh"`）：对外暴露 `exec_ssh`，绑定到一个 SSH 会话。
//! - DB MCP（`kind="db"`）：对外暴露 `exec_sql`，绑定到一个 DB profile；多会话模式
//!   （resource_mode="multi"）下勾选多个连接，由外部 AI 按工具参数 target 自选。
//!
//! 两者各自独立启停、监听地址/端口/token/绑定资源，配置持久化在 `mcp.json`。
//!
//! 命令一览：
//! - [`mcp_start`] / [`mcp_stop`] / [`mcp_status`]：按 kind 启停 / 查询。
//! - [`mcp_save_config`] / [`mcp_load_config`]：读写 `mcp.json` 中该 kind 的配置
//!   （绑定资源、host、port、token、enabled）。
//! - [`mcp_generate_token`]：为该 kind 生成随机 token 并持久化。
//! - [`mcp_respond_approval`]：前端回 exec_ssh/exec_sql 的人工确认结果。

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State};

use crate::error::{AppError, AppResult};
use crate::mcp::approval::McpKind;
use crate::mcp::{start_mcp_server, stop_mcp_server, McpServerStatus};
use crate::state::AppState;

/// MCP 配置文件名（位于应用数据目录下）。
const MCP_CONFIG_FILENAME: &str = "mcp.json";

// ===========================================================================
// 配置数据结构
// ===========================================================================

/// 单个 MCP 实例的配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpInstanceConfig {
    /// 是否启用（前端开关；当前启动逻辑以显式 mcp_start 为准，此字段记录意图）。
    #[serde(default)]
    pub enabled: bool,
    /// 监听地址，默认 `127.0.0.1`（仅本机）。
    ///
    /// 允许任意地址（含 0.0.0.0 / 局域网 IP），由用户自行承担暴露风险。
    #[serde(default = "default_host")]
    pub host: String,
    /// 监听端口。
    #[serde(default)]
    pub port: u16,
    /// Bearer token（未生成则为 None；启动时必须存在）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// 绑定的资源 id：SSH 会话 id / DB profile id（bound_source="config"）或
    /// 终端实例 id（bound_source="terminal"）。仅 `resource_mode == "bound"`
    /// 时必填；`"client"` 模式下忽略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    /// 多机 / 多会话模式（`resource_mode == "multi"`）勾选的资源 id 集合：SSH 为
    /// 会话 id，DB 为 profile id。其它模式下忽略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_ids: Option<Vec<String>>,
    /// 多会话模式（仅 DB + multi）里标记为「只读保护」的连接 id 集合：
    /// 仅允许只读 SQL 与 `export_sql`，写语句与 `source_sql` 在后端硬拦截。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_resource_ids: Option<Vec<String>>,
    /// 资源模式："bound"（绑定本地资源，默认）| "client"（客户端直连，免绑定实例）
    /// | "multi"（多机 / 多会话：SSH 绑定一组会话、DB 勾选一组连接，由外部 AI 按
    /// target 自选目标）。
    ///
    /// - bound：启动要求绑定资源（resourceId），工具参数只传 command/sql，目标从绑定解析，
    ///   凭据从本地 vault 解析。
    /// - client：无需绑定资源，工具参数需携带 host/port/username/password 等目标信息，
    ///   凭据即用即弃、不存储不落日志。适合调用方自带账密表的巡检场景。
    /// - multi：启动要求勾选至少一个目标（resourceIds 非空），工具参数必传 target
    ///   （授权目标的展示名：SSH 为机器名、DB 为连接名），AI 自行决定每次调用落在
    ///   哪个目标上（DB 场景如跨库联查、把数据从一个库搬到另一个库）。
    #[serde(default = "default_resource_mode")]
    pub resource_mode: String,
    /// 绑定来源（仅 bound 模式有效）："config"（绑定会话配置，默认；执行时新建
    /// 短连接）| "terminal"（绑定已打开的终端标签页，命令写入该终端 PTY 执行，
    /// 支持 A→B→C 跳板嵌套场景）。仅 SSH kind 支持 terminal 来源。
    #[serde(default = "default_bound_source")]
    pub bound_source: String,
    /// 绑定的具体数据库名（仅 db kind 的会话配置模式有效）。设置后 exec_sql 只针对
    /// 该库操作；为空则使用 profile 的 default_database。多会话模式（multi）不适用：
    /// 各连接用自己的默认库，或由调用方传 database 参数指定。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_database: Option<String>,
    /// 运行模式（与 AI 助手的执行模式语义一致）：
    /// - `manual`：所有写/执行类调用人工确认；
    /// - `whitelist`：白名单内自动放行，其余人工确认——SSH 为命令白名单
    ///   （复用「设置 → AI」的 SSH 命令白名单）、DB 为只读 SQL（SELECT/
    ///   SHOW/EXPLAIN/DESCRIBE）；
    /// - `auto`：全部自动执行（默认；例外：文件传输 / SQL 文件工具仍强制人工确认）；
    /// - `full`：完全访问，全部自动执行，文件传输与 SQL 文件工具同样不弹确认
    ///   （放开本机任意路径读写，仅建议在完全可信的环境使用）。
    #[serde(default = "default_run_mode")]
    pub run_mode: String,
    /// 旧字段（仅向后兼容读取，不再写出）：旧 mcp.json 的 `autoApprove: true`
    /// 在 [`instance_config`] 中迁移为 `run_mode = "auto"`。
    #[serde(default, skip_serializing)]
    pub auto_approve: bool,
    /// 是否记录执行日志到文本文件（每次启动生成一个日志文件）。默认 true。
    #[serde(default = "default_enable_log")]
    pub enable_log: bool,
    /// 堡垒机目标主机会话的空闲自动回收时长（分钟，仅 SSH + bastion 模式）。
    /// 超时未活动的会话自动断开；0 = 不自动回收。默认 15。
    #[serde(default = "default_idle_timeout_minutes")]
    pub idle_timeout_minutes: u32,
    /// 堡垒机「登录后命令」（仅 SSH + bastion 模式）：进入目标主机后自动执行一次，
    /// 之后的命令都在其上下文（如 `sudo su -` 的 root 登录 shell）中执行。
    /// 空 / 未配置 = 不执行。要求无需交互输入（提权请配免密 sudo）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_login_command: Option<String>,
    /// 「连接保持」时长（分钟，仅 SSH kind）：已认证的连接空闲多久后断开。
    ///
    /// - 会话配置 / 多机模式：`exec_ssh` 复用已认证的连接（每条命令各开一个 exec
    ///   通道），空闲超过该时长后断开。0 = 不保持：每条命令执行完即断开，下次
    ///   重新握手认证。
    /// - 堡垒机模式：作用于基础连接（完成 MFA 的那条）。期间新请求复用它、不再
    ///   要求 MFA；0 = 最后一个目标会话关闭即断开。
    ///
    /// 默认 30，保存即生效。上限见 [`crate::mcp::conn::MAX_KEEP_MINUTES`]。
    #[serde(default = "default_base_idle_minutes")]
    pub base_idle_minutes: u32,
    /// 是否把本地技能库（「设置 › AI › 技能」里配置的技能目录，与 AI 助手共用）开放给
    /// 连接本实例的外部 MCP 客户端：list_skills / load_skill 工具、技能资源与提示词
    /// （见 [`crate::mcp::skills`]）。保存后即时生效，无需重启。默认 true。
    #[serde(default = "default_expose_skills")]
    pub expose_skills: bool,
}

/// 默认对外暴露本地技能：技能目录本来就是为了给 AI 用才配置的，不希望的实例单独关。
fn default_expose_skills() -> bool {
    true
}

/// 默认运行模式：`"auto"`（与设置页默认一致，调用免确认自动执行）。
fn default_run_mode() -> String {
    "auto".into()
}

/// 规范化运行模式：仅 manual / whitelist / auto / full 合法，其余一律回退
/// manual（防配置文件被手动改坏导致意外自动执行）。
pub(crate) fn normalize_run_mode(m: &str) -> String {
    match m {
        "whitelist" | "auto" | "full" => m.into(),
        _ => "manual".into(),
    }
}

/// 默认监听地址：仅本机回环。
///
/// 仅为默认值；用户可改为 0.0.0.0 或局域网 IP 以对局域网/外部开放，
/// 风险由用户自行承担。
fn default_host() -> String {
    "127.0.0.1".into()
}

fn default_enable_log() -> bool {
    true
}

/// 默认堡垒机目标主机会话空闲回收时长（分钟）。
fn default_idle_timeout_minutes() -> u32 {
    15
}

/// 默认「连接保持」时长（分钟）。
fn default_base_idle_minutes() -> u32 {
    30
}

/// 默认资源模式：绑定本地资源（向后兼容；老 mcp.json 无此字段即视为 bound）。
fn default_resource_mode() -> String {
    "bound".into()
}

/// 默认绑定来源：会话配置（向后兼容；老 mcp.json 无此字段即视为 config）。
fn default_bound_source() -> String {
    "config".into()
}

/// 规范化资源模式：仅 `"client"`（直连）、`"multi"`（多机 / 多会话，SSH 与 DB）与
/// `"bastion"`（堡垒机，仅 SSH）为特殊模式，其余一律按 `"bound"` 处理
/// （防配置文件被手动改坏导致意外直连/越权多机）。
pub(crate) fn normalize_resource_mode(m: &str) -> String {
    match m {
        "client" => "client".into(),
        "multi" => "multi".into(),
        "bastion" => "bastion".into(),
        _ => "bound".into(),
    }
}

/// 规范化绑定来源：仅 `"terminal"` 视为终端标签页绑定，其余一律按 `"config"` 处理。
pub(crate) fn normalize_bound_source(s: &str) -> String {
    if s == "terminal" {
        "terminal".into()
    } else {
        "config".into()
    }
}

/// kind 的默认端口。
fn default_port_for(kind: McpKind) -> u16 {
    match kind {
        McpKind::Ssh => 8765,
        McpKind::Db => 8766,
        McpKind::File => 8767,
    }
}

impl McpInstanceConfig {
    /// 该 kind 的默认配置。
    pub fn default_for(kind: McpKind) -> Self {
        Self {
            enabled: false,
            host: default_host(),
            port: default_port_for(kind),
            token: None,
            resource_id: None,
            resource_ids: None,
            read_only_resource_ids: None,
            resource_mode: default_resource_mode(),
            bound_source: default_bound_source(),
            bound_database: None,
            run_mode: default_run_mode(),
            auto_approve: false,
            enable_log: true,
            idle_timeout_minutes: default_idle_timeout_minutes(),
            post_login_command: None,
            base_idle_minutes: default_base_idle_minutes(),
            expose_skills: default_expose_skills(),
        }
    }
}

/// `mcp.json` 根结构：三个 kind 各一份配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpConfigFile {
    #[serde(default = "default_ssh_instance")]
    ssh: McpInstanceConfig,
    #[serde(default = "default_db_instance")]
    db: McpInstanceConfig,
    #[serde(default = "default_file_instance")]
    file: McpInstanceConfig,
}

impl Default for McpConfigFile {
    /// 首次启动（`mcp.json` 不存在）或某个 kind 缺失时，按该 kind 的默认配置
    /// 初始化（端口、运行模式、日志、技能开关等）。不能直接用
    /// `McpInstanceConfig::default()`（derive 出来的全零值，端口为 0）。
    fn default() -> Self {
        Self {
            ssh: default_ssh_instance(),
            db: default_db_instance(),
            file: default_file_instance(),
        }
    }
}

fn default_ssh_instance() -> McpInstanceConfig {
    McpInstanceConfig::default_for(McpKind::Ssh)
}

fn default_db_instance() -> McpInstanceConfig {
    McpInstanceConfig::default_for(McpKind::Db)
}

fn default_file_instance() -> McpInstanceConfig {
    McpInstanceConfig::default_for(McpKind::File)
}

// ===========================================================================
// 配置读写
// ===========================================================================

fn config_path(state: &AppState) -> std::path::PathBuf {
    state.settings_path.as_path().join(MCP_CONFIG_FILENAME)
}

/// 读取 `mcp.json`；文件不存在或解析失败返回默认双配置。
///
/// 解析失败（损坏）时由 json_store 把损坏文件改名留证（`<path>.corrupt-*`）后
/// 返回默认配置——绝不静默覆盖，token/端口等配置事后可从留证文件恢复。
fn read_config_file(state: &AppState) -> McpConfigFile {
    let path = config_path(state);
    crate::storage::json_store::read_json_or_default(&path).unwrap_or_default()
}

/// 写 `mcp.json`（原子写：复用 json_store 的「先写唯一 .tmp 再 rename」两阶段
/// 替换流程，任意时刻崩溃目标文件要么是旧内容要么是完整新内容——裸
/// `std::fs::write` 会留下半个文件，损坏后下次启动静默回默认配置、已配置的
/// token 全部丢失）。
fn write_config_file(state: &AppState, cfg: &McpConfigFile) -> AppResult<()> {
    let path = config_path(state);
    crate::storage::json_store::write_json(&path, cfg)
}

/// 从配置文件取指定 kind 的配置（保证字段非空：host/port 用默认兜底，
/// run_mode 规范化并迁移旧 `autoApprove` 布尔开关）。
fn instance_config(state: &AppState, kind: McpKind) -> McpInstanceConfig {
    let file = read_config_file(state);
    let mut c = match kind {
        McpKind::Ssh => file.ssh,
        McpKind::Db => file.db,
        McpKind::File => file.file,
    };
    // 兜底：host 空则默认，port 为 0 则默认。
    if c.host.trim().is_empty() {
        c.host = default_host();
    }
    if c.port == 0 {
        c.port = default_port_for(kind);
    }
    // 旧配置迁移：autoApprove=true（旧自动放行开关）→ run_mode="auto"；
    // 之后清零旧字段，避免下次保存时重复迁移（字段 skip_serializing 不落盘）。
    if c.auto_approve {
        if normalize_run_mode(&c.run_mode) == "manual" {
            c.run_mode = "auto".into();
        }
        c.auto_approve = false;
    }
    c.run_mode = normalize_run_mode(&c.run_mode);
    c
}

/// 把指定 kind 的配置写回文件（其余 kind 保持不变）。
fn set_instance_config(state: &AppState, kind: McpKind, c: McpInstanceConfig) -> AppResult<()> {
    let mut file = read_config_file(state);
    match kind {
        McpKind::Ssh => file.ssh = c,
        McpKind::Db => file.db = c,
        McpKind::File => file.file = c,
    }
    write_config_file(state, &file)
}

/// 多机 / 多会话模式在启动、勾选前的授权目标校验：逐个确认存在（严格模式，任何
/// 一个查不到即报错并列出缺失项）。
///
/// DB 另要求至少剩一个可用连接：MCP 的 `exec_sql` 只走 MySQL / PostgreSQL 方言，
///SQLite 连接会被跳过，勾选里只有 SQLite 时等于没有目标。
fn validate_multi_targets(state: &AppState, kind: McpKind, ids: &[String]) -> AppResult<()> {
    match kind {
        McpKind::Db => {
            if crate::mcp::exec::multi_databases(state, ids)?.is_empty() {
                return Err(AppError::InvalidInput(
                    "没有可用的连接（DB MCP 仅支持 MySQL / PostgreSQL）".into(),
                ));
            }
            Ok(())
        }
        _ => crate::mcp::exec::multi_machines(state, ids).map(|_| ()),
    }
}

// ===========================================================================
// 命令
// ===========================================================================

/// 启动指定 kind 的 MCP 服务端。
///
/// - `host` / `port` 可选，省略时用配置文件中的值（默认 127.0.0.1 / 8765|8766）。
/// - host 允许任意监听地址（0.0.0.0 / 局域网 IP 亦可），暴露风险由用户自行承担。
/// - token 必须已生成（配置文件中存在），否则返回 Config 错误。
/// - 资源校验按 `resource_mode` 分支：
///   - bound（默认）：必须已绑定资源（resourceId 非空），否则返回错误；
///   - client：无需绑定资源，目标与凭据由调用方在工具参数中传入。
#[tauri::command]
pub async fn mcp_start(
    kind: String,
    host: Option<String>,
    port: Option<u16>,
    state: State<'_, AppState>,
    app: AppHandle,
) -> AppResult<McpServerStatus> {
    let kind = McpKind::parse(&kind);
    let cfg = instance_config(state.inner(), kind);
    // 是否对外暴露本地技能：启动时按配置同步一次（与运行模式一样可被保存配置即时改写）。
    crate::mcp::skills::set_exposes(kind, cfg.expose_skills);
    let resource_mode = normalize_resource_mode(&cfg.resource_mode);
    // 多机 / 多会话模式 SSH 与 DB 支持（File 回退 bound 并告警）。
    let resource_mode = if resource_mode == "multi" && kind == McpKind::File {
        log::warn!(
            "[mcp] {} 不支持多机 / 多会话模式，已回退为单资源绑定",
            kind.label()
        );
        "bound".to_string()
    } else {
        resource_mode
    };
    // 堡垒机模式仅 SSH kind 支持（DB/File 回退 bound 并告警）。
    let resource_mode = if resource_mode == "bastion" && kind != McpKind::Ssh {
        log::warn!(
            "[mcp] {} 不支持堡垒机模式，已回退为单资源绑定",
            kind.label()
        );
        "bound".to_string()
    } else {
        resource_mode
    };

    let host = host.unwrap_or(cfg.host);
    let port = port.unwrap_or(cfg.port);
    let token = cfg
        .token
        // 空白串等同未配置（否则 `"" == ""` 恒真，认证形同虚设）；同时去掉
        // 首尾空白，与 `check_token` 的 trim 比较保持一致。
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            AppError::Config(format!(
                "未配置 {} 的 token（或 token 为空）：请先在 MCP 页面生成 token",
                kind.label()
            ))
        })?;
    // bound 模式要求绑定资源；client 模式（客户端直连）不要求。
    let bound_source = normalize_bound_source(&cfg.bound_source);
    // 终端标签页绑定仅 SSH kind + bound 模式支持；其它 kind 或特殊模式
    // （bastion）强制回退会话配置绑定。
    let bound_source = match (bound_source.as_str(), kind) {
        ("terminal", McpKind::Ssh) if resource_mode == "bound" => "terminal",
        ("terminal", _) => {
            log::warn!(
                "[mcp] {} 不支持终端标签页绑定，已回退为会话配置绑定",
                kind.label()
            );
            "config"
        }
        _ => "config",
    };
    // 多机 / 多会话模式：勾选集合非空且全部存在（启动时校验，执行期 resolve 双保险）。
    let bound_resource_ids = if resource_mode == "multi" {
        let noun = crate::mcp::server::multi_target_noun(kind);
        let ids = cfg.resource_ids.clone().unwrap_or_default();
        if ids.is_empty() {
            return Err(AppError::Config(format!(
                "{} 未勾选任何{}：请先在 MCP 页面勾选至少一个",
                kind.label(),
                noun
            )));
        }
        // 去重（重复 id 无意义；保留勾选顺序——展示顺序与用户勾选一致，
        // 重名后缀编号在 exec::disambiguate_display_names 内按 id 字典序稳定）。
        let mut unique: Vec<String> = Vec::with_capacity(ids.len());
        for id in &ids {
            if !unique.contains(id) {
                unique.push(id.clone());
            }
        }
        if let Err(e) = validate_multi_targets(state.inner(), kind, &unique) {
            return Err(AppError::Config(format!(
                "{}模式{}清单校验失败：{}",
                crate::mcp::server::multi_mode_label(kind),
                noun,
                e
            )));
        }
        unique
    } else {
        Vec::new()
    };
    let read_only_resource_ids = if kind == McpKind::Db && resource_mode == "multi" {
        filter_read_only_ids(
            kind,
            &bound_resource_ids,
            cfg.read_only_resource_ids.as_deref(),
        )
    } else {
        Vec::new()
    };
    let bound_resource_id = if resource_mode == "client" || resource_mode == "multi" {
        None
    } else if bound_source == "terminal" {
        // 终端标签页绑定：校验终端存在且为 SSH 终端（启动时校验，避免每次调用都报错）。
        let id = cfg.resource_id.ok_or_else(|| {
            AppError::Config(
                "SSH MCP 未绑定终端标签页：请先在 MCP 页面选择一个已打开的终端标签页".into(),
            )
        })?;
        if !crate::mcp::exec::ssh_terminal_exists(state.inner(), &id) {
            return Err(AppError::Config(format!(
                "绑定的终端标签页不存在或已断开（终端可能已关闭），请重新绑定（当前 id: {}）",
                id
            )));
        }
        Some(id)
    } else {
        Some(cfg.resource_id.ok_or_else(|| {
            AppError::Config(format!(
                "{} 未绑定资源：请先在 MCP 页面选择一个{}，或开启「客户端直连模式」",
                kind.label(),
                match (kind, resource_mode.as_str()) {
                    (McpKind::Ssh, "bastion") => "堡垒机会话配置（即堡垒机服务器的 SSH 会话）",
                    (McpKind::Ssh, _) => "SSH 会话",
                    (McpKind::Db, _) => "数据库连接",
                    (McpKind::File, _) => "文件账号",
                }
            ))
        })?)
    };

    // 「连接保持」时长（仅 SSH kind 使用）：钳制到配置上限，防手动改坏 mcp.json
    // 填入天文数字。
    let conn_keep_minutes = cfg
        .base_idle_minutes
        .min(crate::mcp::conn::MAX_KEEP_MINUTES);
    // 堡垒机运行参数（其它模式忽略）：登录后命令去空白，空的按"不执行"处理。
    let bastion = crate::mcp::bastion::BastionOptions {
        post_login_command: cfg
            .post_login_command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_default()
            .to_string(),
        session_idle_minutes: cfg.idle_timeout_minutes,
    };

    start_mcp_server(
        kind,
        app,
        state.inner().clone(),
        host,
        port,
        token,
        bound_resource_id,
        bound_resource_ids,
        read_only_resource_ids,
        bound_source.to_string(),
        cfg.bound_database,
        resource_mode,
        cfg.run_mode,
        cfg.enable_log,
        conn_keep_minutes,
        bastion,
    )
    .await?;
    let status = crate::mcp::mcp_server_status(kind);
    // 审计：MCP 服务端一旦启动，外部 AI 客户端就能操作它绑定的服务器 / 数据库。
    // 监听地址与端口一并留痕——它决定谁能连上来。
    crate::audit::security(
        state.inner(),
        "mcp",
        "mcp_start",
        kind.label(),
        format!(
            "启动 MCP 服务端（{}）：{}:{}",
            kind.label(),
            status.host,
            status.port
        ),
        serde_json::json!({
            "kind": kind.label(),
            "host": status.host,
            "port": status.port,
        }),
        &Ok(()),
    );
    Ok(status)
}

/// 停止指定 kind 的 MCP 服务端。
#[tauri::command]
pub fn mcp_stop(kind: String, state: State<'_, AppState>) -> AppResult<()> {
    let result = stop_mcp_server(McpKind::parse(&kind));
    let label = McpKind::parse(&kind).label();
    crate::audit::security(
        state.inner(),
        "mcp",
        "mcp_stop",
        label,
        format!("停止 MCP 服务端（{label}）"),
        serde_json::json!({ "kind": label }),
        &result,
    );
    result
}

/// 查询指定 kind 的 MCP 服务端状态。
#[tauri::command]
pub fn mcp_status(kind: String) -> AppResult<McpServerStatus> {
    Ok(crate::mcp::mcp_server_status(McpKind::parse(&kind)))
}

/// 保存指定 kind 的配置（绑定资源 / host / port / enabled / token / run_mode）。
///
/// 前端在用户改了绑定、地址、端口、开关后调用。**不直接重启服务**——若服务在运行，
/// 前端应先 mcp_stop 再 mcp_start 生效（本命令只持久化配置）。
/// 例外：`run_mode`、`exposeSkills`、`baseIdleMinutes`（连接保持）的改动**立即生效**
/// （更新运行时取值，无需重启）。
///
/// async + `spawn_blocking`：读 + 原子写 `mcp.json` 属阻塞文件 IO，跑在主线程
/// 会冻结整个窗口。
#[tauri::command]
pub async fn mcp_save_config(
    kind: String,
    config: McpInstanceConfig,
    state: State<'_, AppState>,
) -> AppResult<()> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let kind = McpKind::parse(&kind);
        // host 不做地址限制：允许 0.0.0.0 / 局域网 IP 等任意监听地址（空值允许——
        // 启动时回退默认 127.0.0.1）。
        // run_mode 立即生效（无需重启服务）。
        let mut config = config;
        config.run_mode = normalize_run_mode(&config.run_mode);
        if kind == McpKind::Db {
            let allowed = config.resource_ids.as_deref().unwrap_or(&[]);
            let ro = filter_read_only_ids(kind, allowed, config.read_only_resource_ids.as_deref());
            config.read_only_resource_ids = if ro.is_empty() { None } else { Some(ro) };
        } else {
            config.read_only_resource_ids = None;
        }
        crate::mcp::server::set_run_mode(kind, &config.run_mode);
        // 本地技能开关同样立即生效（无需重启服务）。
        crate::mcp::skills::set_exposes(kind, config.expose_skills);
        let saved = set_instance_config(state.inner(), kind, config);
        // 「连接保持」时长同样立即生效（SSH kind）：回收任务每轮都重新读取，调小后
        // 下一轮扫描即按新值回收。
        if saved.is_ok() && kind == McpKind::Ssh {
            crate::mcp::conn::set_keep_minutes(
                instance_config(state.inner(), kind).base_idle_minutes,
            );
        }
        // 审计：运行模式（manual / whitelist / auto / full）决定外部调用是否免确认，
        // 监听地址决定谁能连。token 不进审计。
        if saved.is_ok() {
            let cfg = instance_config(state.inner(), kind);
            crate::audit::security(
                state.inner(),
                "mcp",
                "mcp_config_change",
                kind.label(),
                format!(
                    "保存 MCP 配置（{}）：运行模式 {}，监听 {}:{}",
                    kind.label(),
                    cfg.run_mode,
                    cfg.host,
                    cfg.port
                ),
                serde_json::json!({
                    "kind": kind.label(),
                    "enabled": cfg.enabled,
                    "host": cfg.host,
                    "port": cfg.port,
                    "runMode": cfg.run_mode,
                    "resourceMode": cfg.resource_mode,
                }),
                &Ok(()),
            );
        }
        saved
    })
    .await
    .map_err(|e| AppError::Config(format!("保存 MCP 配置任务失败: {}", e)))?
}

/// 读取指定 kind 的配置。
#[tauri::command]
pub async fn mcp_load_config(
    kind: String,
    state: State<'_, AppState>,
) -> AppResult<McpInstanceConfig> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        Ok(instance_config(state.inner(), McpKind::parse(&kind)))
    })
    .await
    .map_err(|e| AppError::Config(format!("读取 MCP 配置任务失败: {}", e)))?
}

/// 运行中热切换绑定的资源（会话配置 / 终端标签页），立即生效无需重启。
///
/// - `bound_source`："config"（会话配置）| "terminal"（终端标签页，仅 SSH kind）。
/// - `resource_id`：会话配置 id 或终端实例 id。
///
/// 同时把新绑定持久化到 mcp.json（与 `mcp_save_config` 各自独立，二者都会落盘）。
/// 服务未运行时只保存配置（启动时生效）。
#[tauri::command]
pub async fn mcp_rebind(
    kind: String,
    bound_source: String,
    resource_id: String,
    state: State<'_, AppState>,
) -> AppResult<()> {
    let kind = McpKind::parse(&kind);
    let bound_source = normalize_bound_source(&bound_source);

    // 终端标签页绑定仅 SSH kind 支持。
    if bound_source == "terminal" && kind != McpKind::Ssh {
        return Err(AppError::InvalidInput(format!(
            "{} 不支持终端标签页绑定，请绑定{}",
            kind.label(),
            match kind {
                McpKind::Ssh => "SSH 会话",
                McpKind::Db => "数据库连接",
                McpKind::File => "文件账号",
            }
        )));
    }
    // 终端绑定要求终端当前存在且为 SSH 终端。
    if bound_source == "terminal" && !crate::mcp::exec::ssh_terminal_exists(state.inner(), &resource_id)
    {
        return Err(AppError::NotFound(format!(
            "终端标签页不存在或已断开（终端可能已关闭），请重新选择"
        )));
    }

    // 热切换运行中的实例（未运行时仅提示，不视为错误——配置已保存，启动时生效）。
    match crate::mcp::server::rebind_mcp(kind, &bound_source, &resource_id) {
        Ok(()) => {}
        Err(e) => log::info!("[mcp] {} 热切换跳过：{}", kind.label(), e),
    }

    // 持久化配置。
    let mut cfg = instance_config(state.inner(), kind);
    cfg.bound_source = bound_source;
    cfg.resource_id = Some(resource_id);
    set_instance_config(state.inner(), kind, cfg)
}

/// 过滤并去重多会话只读连接集合：仅 DB 有效，且只保留在当前已勾选集合里的 id。
fn filter_read_only_ids(kind: McpKind, allowed: &[String], raw: Option<&[String]>) -> Vec<String> {
    if kind != McpKind::Db {
        return Vec::new();
    }
    let Some(ids) = raw else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if allowed.contains(id) && !out.contains(id) {
            out.push(id.clone());
        }
    }
    out
}

/// 运行中热切换多机 / 多会话模式的授权目标集合（SSH + multi / DB + multi），
/// 立即生效无需重启。
///
/// - `resource_ids`：勾选的资源 id 集合（SSH 会话 id / DB profile id；非空；
///   去重保留顺序；逐个校验存在）。
/// - `read_only_resource_ids`：可选，DB 多会话里标记为「只读保护」的连接 id 集合
///   （自动裁剪到 `resource_ids` 内；省略时保留已保存配置里的交集）。
///
/// 同时把新集合持久化到 mcp.json。返回值：
/// - `true`：服务正以 multi 模式运行，新集合已热切换即时生效；
/// - `false`：未热切换（服务未运行，或正以其它模式运行——切换模式需重启），
///   配置已保存，服务（重）启动时生效。
#[tauri::command]
pub async fn mcp_rebind_multi(
    kind: String,
    resource_ids: Vec<String>,
    read_only_resource_ids: Option<Vec<String>>,
    state: State<'_, AppState>,
) -> AppResult<bool> {
    let kind = McpKind::parse(&kind);
    if kind == McpKind::File {
        return Err(AppError::InvalidInput(format!(
            "{} 不支持多机 / 多会话模式（仅 SSH MCP 与 DB MCP 支持）",
            kind.label()
        )));
    }
    if resource_ids.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "{}模式至少需要勾选一个{}",
            crate::mcp::server::multi_mode_label(kind),
            crate::mcp::server::multi_target_noun(kind)
        )));
    }
    // 去重（保留顺序）并校验全部存在。
    let mut unique: Vec<String> = Vec::with_capacity(resource_ids.len());
    for id in &resource_ids {
        if !unique.contains(id) {
            unique.push(id.clone());
        }
    }
    validate_multi_targets(state.inner(), kind, &unique)?;

    let mut cfg = instance_config(state.inner(), kind);
    let ro_ids = match read_only_resource_ids {
        Some(ro) => filter_read_only_ids(kind, &unique, Some(&ro)),
        None => filter_read_only_ids(kind, &unique, cfg.read_only_resource_ids.as_deref()),
    };

    // 热切换运行中的实例：区分"已生效"与"未生效（仅保存）"，前端据此给出
    // 准确提示——避免服务以其它模式运行时误导用户"已即时生效"。
    let hot_applied = match crate::mcp::server::rebind_mcp_multi(kind, &unique, &ro_ids) {
        Ok(()) => true,
        Err(e) => {
            log::info!(
                "[mcp] {} {}热切换跳过：{}",
                kind.label(),
                crate::mcp::server::multi_mode_label(kind),
                e
            );
            false
        }
    };

    // 持久化配置。
    cfg.resource_ids = Some(unique);
    cfg.read_only_resource_ids = if ro_ids.is_empty() { None } else { Some(ro_ids) };
    cfg.resource_mode = "multi".into();
    set_instance_config(state.inner(), kind, cfg)?;
    Ok(hot_applied)
}

/// 为指定 kind 生成随机 token（uuid 去横线），写入配置文件并返回。
///
/// 服务运行中时同步更换运行中的 token（旧 token 立即失效），无需重启。
#[tauri::command]
pub async fn mcp_generate_token(kind: String, state: State<'_, AppState>) -> AppResult<String> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let kind = McpKind::parse(&kind);
        let mut cfg = instance_config(state.inner(), kind);
        let token = uuid::Uuid::new_v4().simple().to_string();
        cfg.token = Some(token.clone());
        set_instance_config(state.inner(), kind, cfg)?;
        // 配置落盘后再换运行中的 token：写盘失败时不留下"文件与运行值不一致"。
        crate::mcp::server::rotate_token(kind, &token);
        Ok(token)
    })
    .await
    .map_err(|e| AppError::Config(format!("生成 MCP token 任务失败: {}", e)))?
}

/// `mcp.json` 被整体替换（备份导入 / 配置同步拉取）后，让运行中的服务改用文件里的
/// token。
///
/// 与 [`mcp_generate_token`] 的热轮换同理：不换的话，页面显示的是新 token、服务
/// 校验的还是旧的——客户端用新 token 被 401，用户以为已经作废的旧 token 反而
/// 继续有效。未运行的 kind 不受影响（下次启动自然读新值）；值没变的服务不动。
pub(crate) fn rotate_running_tokens(state: &AppState) {
    for kind in [McpKind::Ssh, McpKind::Db, McpKind::File] {
        if let Some(token) = instance_config(state, kind).token {
            crate::mcp::server::rotate_token(kind, &token);
        }
    }
}

/// 前端回确认结果（exec_ssh/exec_sql 的人工确认）。
///
/// `approved=true` 允许执行；`false` 拒绝。返回是否命中 pending 请求。
#[tauri::command]
pub async fn mcp_respond_approval(
    request_id: String,
    approved: bool,
    state: State<'_, AppState>,
) -> AppResult<bool> {
    let hit = state.approval_registry.respond(&request_id, approved).await;
    Ok(hit)
}

/// 前端在终端上检测到 ZMODEM 会话时调用：认领 MCP 为该终端登记的上传 / 下载请求。
///
/// `direction` 为 `"download"`（远端 sz）或 `"upload"`（远端 rz）。只有这次会话
/// 确实是登记的那条命令拉起来的（终端输出里带有登记时写入的标记）才会被认领；
/// 没有匹配的请求返回 None，前端照常走交互流程。
#[tauri::command]
pub fn mcp_zmodem_take(
    instance_id: String,
    direction: String,
    state: State<'_, AppState>,
) -> Option<crate::mcp::zmodem::Claim> {
    crate::mcp::zmodem::take(state.inner(), &instance_id, &direction)
}

/// 前端回报 MCP 发起的 ZMODEM 传输：`outcome` 为 None 表示已开始传输，否则是
/// 最终结果。返回是否命中待处理的请求。
#[tauri::command]
pub fn mcp_zmodem_report(
    request_id: String,
    outcome: Option<crate::mcp::zmodem::Outcome>,
) -> bool {
    crate::mcp::zmodem::report(&request_id, outcome)
}

// ===========================================================================
// 执行日志
// ===========================================================================

/// 日志内容返回结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpLogContent {
    /// 日志文件名（无日志时为空）。
    pub filename: String,
    /// 日志内容（最近 `max_lines` 行）。
    pub content: String,
    /// 日志文件是否存在。
    pub exists: bool,
}

/// 读取指定 kind 的**最新**日志文件的尾部内容（前端日志面板轮询用）。
///
/// 在 `mcp-logs/` 目录下按文件名（含时间戳）找到该 kind 最新的 `mcp-<kind>-*.log`，
/// 返回最近 `max_lines` 行（默认 500）。服务未运行 / 无日志时 `exists=false`。
///
/// async + 只读文件尾部：日志文件可达数 MB 且前端每 1.5s 轮询一次，此前的
/// 同步整文件 `read_to_string` + 全量行收集跑在主线程，造成周期性整窗冻结。
#[tauri::command]
pub async fn mcp_log(
    kind: String,
    max_lines: Option<usize>,
    app: AppHandle,
) -> AppResult<McpLogContent> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let kind = McpKind::parse(&kind);
        let kind_str = match kind {
            McpKind::Ssh => "ssh",
            McpKind::Db => "db",
            McpKind::File => "file",
        };
        let log_dir = state.data_dir.join("mcp-logs");
        let prefix = format!("mcp-{}-", kind_str);

        // 收集该 kind 的日志文件，按文件名排序（时间戳定宽，字典序即时间序）。
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&log_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with(&prefix) && n.ends_with(".log"))
                    .unwrap_or(false)
            })
            .collect();
        files.sort();

        match files.pop() {
            Some(path) => {
                let tail = tail_read_lines(&path, max_lines.unwrap_or(500)).unwrap_or_default();
                let filename = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                Ok(McpLogContent {
                    filename,
                    content: tail,
                    exists: true,
                })
            }
            None => Ok(McpLogContent {
                filename: String::new(),
                content: String::new(),
                exists: false,
            }),
        }
    })
    .await
    .map_err(|e| AppError::Ssh(format!("读取 MCP 日志任务失败: {}", e)))?
}

/// 只读文件尾部的 `max_lines` 行（按行均 2KiB 估算容量，64KiB~4MiB 限幅）。
///
/// 从中部起读时首行大概率被截半，直接丢弃避免渲染残行。
fn tail_read_lines(path: &std::path::Path, max_lines: usize) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len() as usize;
    let cap = (max_lines * 2 * 1024).clamp(64 * 1024, 4 * 1024 * 1024);
    let start = len.saturating_sub(cap);
    f.seek(SeekFrom::Start(start as u64))?;
    let mut buf = vec![0u8; len - start];
    f.read_exact(&mut buf)?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    Ok(if lines.len() > max_lines {
        lines[lines.len() - max_lines..].join("\n")
    } else {
        lines.join("\n")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_kind_defaults(cfg: &McpInstanceConfig, port: u16) {
        assert!(!cfg.enabled);
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, port);
        assert_eq!(cfg.resource_mode, "bound");
        assert_eq!(cfg.bound_source, "config");
        assert_eq!(cfg.run_mode, "auto");
        assert!(cfg.enable_log);
        assert_eq!(cfg.idle_timeout_minutes, 15);
        assert_eq!(cfg.base_idle_minutes, 30);
        assert!(cfg.expose_skills);
    }

    /// 首次启动（没有 mcp.json）：三个 kind 都按各自默认值初始化。不能是
    /// `McpInstanceConfig::default()`（derive 出来的全零值：端口 0、日志与技能开关全关）。
    #[test]
    fn config_file_default_uses_per_kind_defaults() {
        let file = McpConfigFile::default();
        assert_kind_defaults(&file.ssh, 8765);
        assert_kind_defaults(&file.db, 8766);
        assert_kind_defaults(&file.file, 8767);
    }

    /// 旧版 mcp.json 只写了部分 kind：缺失的按该 kind 的默认值补齐。
    #[test]
    fn missing_kind_in_file_gets_kind_defaults() {
        let file: McpConfigFile =
            serde_json::from_str(r#"{"ssh":{"port":9000,"runMode":"manual"}}"#).unwrap();
        assert_eq!(file.ssh.port, 9000);
        assert_eq!(file.ssh.run_mode, "manual");
        assert_eq!(file.ssh.host, "127.0.0.1");
        assert!(file.ssh.enable_log);
        assert!(file.ssh.expose_skills);
        assert_kind_defaults(&file.db, 8766);
        assert_kind_defaults(&file.file, 8767);
    }

    /// kind 在文件里但没有 runMode（旧版本还没这个字段）：落默认值 auto。
    #[test]
    fn missing_run_mode_defaults_to_auto() {
        let file: McpConfigFile = serde_json::from_str(r#"{"db":{"token":"t"}}"#).unwrap();
        assert_eq!(file.db.run_mode, "auto");
        assert_eq!(file.db.token.as_deref(), Some("t"));
    }

    /// 已保存的运行模式原样保留；非法值回退 manual（不随默认值放宽而放宽）。
    #[test]
    fn normalize_run_mode_falls_back_to_manual() {
        assert_eq!(normalize_run_mode("manual"), "manual");
        assert_eq!(normalize_run_mode("whitelist"), "whitelist");
        assert_eq!(normalize_run_mode("auto"), "auto");
        assert_eq!(normalize_run_mode("full"), "full");
        assert_eq!(normalize_run_mode(""), "manual");
        assert_eq!(normalize_run_mode("bogus"), "manual");
    }
}
