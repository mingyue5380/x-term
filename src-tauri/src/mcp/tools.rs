//! MCP 工具定义与元信息（tools/list 的 inputSchema + 校验/描述/白名单判定）。
//!
//! 从 server.rs 迁出的「纯函数」层：不持有连接与状态机，只按
//! `(kind, resource_mode, bound_source, bound_database, machines, databases)` 生成
//! 工具定义，或按工具名给出只读性 / 白名单语义 / 日志与确认卡片文案。
//! 以后新增工具只需改本模块（定义 + 元信息）与 server.rs 的执行分派。
//!
//! 白名单语义（与 AI 助手的执行模式一致）：
//! - `exec_sql`：只读 SQL 自动放行；
//! - `exec_ssh` / `bastion_session_exec`：命中「设置 → AI」SSH 命令白名单放行；
//! - `bastion_create_session` / `bastion_close_session`：连接生命周期操作，
//!   不在目标主机执行命令，白名单模式直接放行。

use serde_json::{json, Value};

use crate::mcp::approval::McpKind;
use crate::mcp::exec::{self, MultiDatabase, MultiMachine};
use crate::state::AppState;

// ===========================================================================
// 名称 / 只读性 / 白名单
// ===========================================================================

/// 该 kind 的 MCP 实例是否支持指定工具。
///
/// SSH MCP 暴露 exec_ssh + 3 个文件工具（多机模式另含 list_machines；堡垒机
/// 模式另含 7 个 bastion_* 工具；终端标签页绑定下 upload_file / download_file
/// 经 ZMODEM 执行、没有 list_files）；DB MCP 暴露 exec_sql + SQL 文件工具
/// export_sql / source_sql（多会话模式另含 list_databases）。三个 kind 另有
/// 通用的本地技能工具 list_skills / load_skill（与资源模式无关，是否开放由
/// [`crate::mcp::skills::exposes`] 决定）。
pub(crate) fn kind_supports_tool(kind: McpKind, name: &str) -> bool {
    matches!(
        (kind, name),
        (McpKind::Ssh, "exec_ssh")
            | (McpKind::Ssh, "list_files")
            | (McpKind::Ssh, "upload_file")
            | (McpKind::Ssh, "download_file")
            | (McpKind::Ssh, "list_machines")
            | (McpKind::Ssh, "bastion_list_hosts")
            | (McpKind::Ssh, "bastion_create_session")
            | (McpKind::Ssh, "bastion_session_exec")
            | (McpKind::Ssh, "bastion_close_session")
            | (McpKind::Ssh, "bastion_list_sessions")
            | (McpKind::Ssh, "bastion_upload_file")
            | (McpKind::Ssh, "bastion_download_file")
            | (McpKind::Ssh, "list_skills")
            | (McpKind::Ssh, "load_skill")
            | (McpKind::Db, "exec_sql")
            | (McpKind::Db, "list_databases")
            | (McpKind::Db, "export_sql")
            | (McpKind::Db, "source_sql")
            | (McpKind::Db, "list_skills")
            | (McpKind::Db, "load_skill")
            | (McpKind::File, "list_files")
            | (McpKind::File, "upload_file")
            | (McpKind::File, "download_file")
            | (McpKind::File, "list_skills")
            | (McpKind::File, "load_skill")
    )
}

/// 本地技能工具（list_skills / load_skill）：与 kind / 资源模式无关，不依赖绑定目标。
pub(crate) fn is_skill_tool(name: &str) -> bool {
    matches!(name, "list_skills" | "load_skill")
}

/// 工具是否为只读（跳过人工确认）。`list_files` / `list_machines`（多机元数据）/
/// `list_databases`（多会话元数据）与 `bastion_list_hosts`（读资产菜单）/
/// `bastion_list_sessions`（会话元数据）与本地技能工具只读。
pub(crate) fn is_readonly_tool(name: &str) -> bool {
    matches!(
        name,
        "list_files"
            | "list_machines"
            | "list_databases"
            | "bastion_list_hosts"
            | "bastion_list_sessions"
            | "list_skills"
            | "load_skill"
    )
}

/// 白名单运行模式下，本次调用是否落在白名单内（可自动放行）。
///
/// - `exec_sql`：只读 SQL（SELECT / SHOW / EXPLAIN / DESCRIBE / DESC，
///   与 AI SQL 助手的"白名单运行"同一判定）；
/// - `exec_ssh` / `bastion_session_exec`：命令命中「设置 → AI」的 SSH 命令白名单
///   **且不是危险命令**（与 AI 助手同一语义：`whitelist` 模式下 `w && !dangerous`）。
///   历史缺陷（2026-11-25 审查 A3）：此前只看白名单，`systemctl restart nginx`
///   被加白后 `systemctl reboot` 也免确认；现在与 AI 路径一致，危险命令仍需确认；
/// - `bastion_create_session` / `bastion_close_session`：连接生命周期操作（不在
///   目标主机执行命令），白名单模式自动放行；
/// - 其它工具：一律不自动（走人工确认）。
pub(crate) fn is_whitelist_auto(state: &AppState, name: &str, arguments: &Value) -> bool {
    match name {
        "exec_sql" => arguments
            .get("sql")
            .and_then(Value::as_str)
            .map(crate::ai::tools::is_readonly_sql)
            .unwrap_or(false),
        "bastion_create_session" | "bastion_close_session" => true,
        "exec_ssh" | "bastion_session_exec" => {
            let cmd = match arguments.get("command").and_then(Value::as_str) {
                Some(c) => c,
                None => return false,
            };
            // 白名单复用 AI 助手的设置（含内存缓存；读取失败按无白名单处理）。
            let whitelist = crate::config::settings_load_inner(state)
                .map(|s| s.ai.ssh_agent.command_whitelist)
                .unwrap_or_default();
            crate::ai::tools::is_whitelisted(cmd, &whitelist)
                && !crate::ai::tools::is_dangerous(name, arguments, None)
        }
        _ => false,
    }
}

// ===========================================================================
// 日志详情与确认卡片文案
// ===========================================================================

/// 只读工具的日志详情（按工具名提取关键字段）。
pub(crate) fn readonly_detail(name: &str, arguments: &Value) -> String {
    match name {
        "list_files" => {
            let path = arguments.get("path").and_then(Value::as_str).unwrap_or("");
            format!("list_files: {}", path)
        }
        "bastion_list_hosts" => "读取堡垒机资产菜单".to_string(),
        "bastion_list_sessions" => "列出堡垒机会话".to_string(),
        "list_databases" => "列出授权数据库连接清单".to_string(),
        "list_skills" => {
            let query = arguments
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if query.is_empty() {
                "列出本地技能目录".to_string()
            } else {
                format!("列出本地技能目录: {}", exec::truncate_log(query, 100))
            }
        }
        "load_skill" => {
            let name = arguments.get("name").and_then(Value::as_str).unwrap_or("");
            let file = arguments
                .get("file")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if file.is_empty() {
                format!("加载本地技能: {}", exec::truncate_log(name, 100))
            } else {
                format!(
                    "加载本地技能文件: {}/{}",
                    exec::truncate_log(name, 100),
                    exec::truncate_log(file, 200)
                )
            }
        }
        _ => name.to_string(),
    }
}

/// 按工具名生成执行内容原文（用于日志，不含密码）。
pub(crate) fn exec_detail_for(name: &str, arguments: &Value) -> String {
    match name {
        "exec_ssh" => {
            let cmd = arguments
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("command: {}", cmd)
        }
        "exec_sql" => {
            let sql = arguments.get("sql").and_then(Value::as_str).unwrap_or("");
            format!("sql: {}", sql)
        }
        // 导出 / source：记导出对象与本地路径（不记查询全文——可能很长且含敏感值）。
        "export_sql" => {
            let what = if exec::arg_all_tables(arguments) {
                match arguments
                    .get("database")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(db) => format!("整库 {db} 全部表"),
                    None => "整库全部表".to_string(),
                }
            } else if let Some(arr) = arguments.get("tables").and_then(Value::as_array) {
                let names: Vec<&str> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                if names.len() == 1 {
                    format!("表 {}", names[0])
                } else if !names.is_empty() {
                    let preview = names.iter().take(3).copied().collect::<Vec<_>>().join("、");
                    let suffix = if names.len() > 3 { " 等" } else { "" };
                    format!("{} 张表（{preview}{suffix}）", names.len())
                } else {
                    "(空表列表)".to_string()
                }
            } else {
                arguments
                    .get("table")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|t| format!("表 {t}"))
                    .or_else(|| {
                        arguments
                            .get("sql")
                            .and_then(Value::as_str)
                            .map(|s| format!("查询 {}", exec::truncate_log(s.trim(), 80)))
                    })
                    .unwrap_or_else(|| "(未指定对象)".to_string())
            };
            format!(
                "{what} → {}",
                arguments
                    .get("localPath")
                    .and_then(Value::as_str)
                    .unwrap_or("")
            )
        }
        "source_sql" => format!(
            "执行 SQL 文件: {}",
            arguments
                .get("localPath")
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
        "list_files" => {
            let path = arguments.get("path").and_then(Value::as_str).unwrap_or("");
            format!("path: {}", path)
        }
        "upload_file" | "download_file" | "bastion_download_file" => {
            let local = arguments
                .get("localPath")
                .and_then(Value::as_str)
                .unwrap_or("");
            let remote = arguments
                .get("remotePath")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("{}: {} ⇄ {}", name, local, remote)
        }
        "bastion_create_session" => {
            let host = arguments.get("host").and_then(Value::as_str).unwrap_or("");
            format!("连接目标主机: {}", host)
        }
        "bastion_session_exec" => {
            let sid = arguments
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cmd = arguments
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("session {} | command: {}", sid, cmd)
        }
        "bastion_close_session" => {
            let sid = arguments
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("关闭会话: {}", sid)
        }
        "bastion_upload_file" => {
            let sid = arguments
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let local = arguments
                .get("localPath")
                .and_then(Value::as_str)
                .unwrap_or("");
            let remote = arguments
                .get("remotePath")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("session {} | 上传: {} → {}", sid, local, remote)
        }
        other => other.to_string(),
    }
}

/// 生成 exec_ssh 的可读描述（用于确认弹窗）。`resource` 为绑定的 SSH 会话名。
fn describe_exec_ssh(arguments: &Value, resource: &str) -> String {
    let cmd = arguments
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("");
    format!("[SSH MCP · {}] 执行命令: {}", resource, cmd)
}

/// 生成 exec_sql 的可读描述（用于确认弹窗）。`resource` 为绑定的 DB profile 名。
fn describe_exec_sql(arguments: &Value, resource: &str) -> String {
    let sql = arguments.get("sql").and_then(Value::as_str).unwrap_or("");
    let preview: String = sql.chars().take(80).collect();
    format!("[DB MCP · {}] {}", resource, preview)
}

/// 生成 export_sql 的可读描述（确认弹窗）：导出什么、写到哪个本地路径。
/// 与文件传输工具一样必须让用户看到完整的本地路径。
fn describe_export_sql(arguments: &Value, resource: &str) -> String {
    let text = |key: &str| {
        arguments
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let tables: Vec<&str> = arguments
        .get("tables")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let what = if exec::arg_all_tables(arguments) {
        match text("database") {
            Some(db) => format!("导出库 {db} 的全部表"),
            None => "导出整库全部表".to_string(),
        }
    } else if !tables.is_empty() {
        if tables.len() == 1 {
            format!("导出表 {}", tables[0])
        } else {
            let preview = tables
                .iter()
                .take(3)
                .copied()
                .collect::<Vec<_>>()
                .join("、");
            let suffix = if tables.len() > 3 { " 等" } else { "" };
            format!("导出 {} 张表（{preview}{suffix}）", tables.len())
        }
    } else {
        match (text("table"), text("sql")) {
            (Some(t), _) => match text("where") {
                Some(w) => format!("导出表 {t}（过滤: {}）", exec::truncate_log(w, 60)),
                None => format!("导出表 {t}"),
            },
            (_, Some(sql)) => format!(
                "导出查询结果 → 表 {}（查询: {}）",
                text("insertInto").unwrap_or("?"),
                sql.chars().take(80).collect::<String>()
            ),
            _ => "导出".to_string(),
        }
    };
    format!(
        "[DB MCP · {}] {what} → 本地文件 {}",
        resource,
        text("localPath").unwrap_or("?")
    )
}

/// 生成 source_sql 的可读描述（确认弹窗）：执行哪个本地文件。
fn describe_source_sql(arguments: &Value, resource: &str) -> String {
    let path = arguments
        .get("localPath")
        .and_then(Value::as_str)
        .unwrap_or("?");
    format!("[DB MCP · {resource}] 执行本地 SQL 文件: {path}（文件里的全部语句）")
}

/// 审批弹窗前快速扫描 `source_sql` 文件的体积上限（64 MiB）：超过则只显示大小，
/// 避免大文件把确认弹窗卡住（执行时仍按 [`crate::database::sqlfile::MAX_SQL_FILE_BYTES`] 完整校验）。
const SOURCE_PRECHECK_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// 确认卡片上最多列出的高危语句条数。
const SOURCE_PRECHECK_MAX_DANGERS: usize = 3;

/// `source_sql` 审批卡片的本地文件预检结果（**只展示给本机用户看，绝不在审批前返回给外部 AI**）。
#[derive(Debug, Clone)]
pub(crate) struct SourcePrecheck {
    /// 拼在确认卡片描述下方的多行摘要。
    pub summary: String,
    /// 文件包含高危语句（DROP / TRUNCATE / 无 WHERE DELETE 等）：卡片红色高亮。
    pub dangerous: bool,
    /// 高危提示文案（供确认卡片红色提示条显示）。
    pub danger_hint: Option<String>,
}

/// 预检本地 SQL 文件（同步 IO，调用方放阻塞线程池）：读取文件大小、按方言切分并
/// 复用 [`crate::database::sqlfile::inspect_script`] 找出高危语句，供 MCP 审批弹窗展示。
///
/// 任何读取 / 校验错误都只转成卡片上的提示文本而不提前报错返回 AI，避免外部 AI
/// 在未经用户批准前借报错信息探测本机文件系统。
pub(crate) fn precheck_source_sql(path: &str, kind: &str) -> SourcePrecheck {
    use crate::database::sqlfile;

    let trimmed = path.trim();
    if trimmed.is_empty() {
        return SourcePrecheck {
            summary: "⚠ 预检提示：未提供本地文件路径".into(),
            dangerous: false,
            danger_hint: None,
        };
    }
    let meta = match std::fs::metadata(trimmed) {
        Ok(m) => m,
        Err(e) => {
            return SourcePrecheck {
                summary: format!("⚠ 预检提示：无法读取该文件（{e}），确认后执行也会失败"),
                dangerous: false,
                danger_hint: None,
            };
        }
    };
    if !meta.is_file() {
        return SourcePrecheck {
            summary: "⚠ 预检提示：该路径不是普通文件，确认后执行也会失败".into(),
            dangerous: false,
            danger_hint: None,
        };
    }
    let size = meta.len();
    if size > sqlfile::MAX_SQL_FILE_BYTES {
        return SourcePrecheck {
            summary: format!(
                "⚠ 预检提示：文件大小 {} 超过上限 {} MB，确认后执行也会失败",
                sqlfile::human_bytes(size),
                sqlfile::MAX_SQL_FILE_BYTES / (1024 * 1024)
            ),
            dangerous: false,
            danger_hint: None,
        };
    }
    if size > SOURCE_PRECHECK_MAX_BYTES {
        return SourcePrecheck {
            summary: format!(
                "文件预检：{}（文件较大，跳过审批前全文扫描，确认后仍会完整校验并顺序执行）",
                sqlfile::human_bytes(size)
            ),
            dangerous: false,
            danger_hint: None,
        };
    }
    let file = match sqlfile::read_sql_script(trimmed) {
        Ok(f) => f,
        Err(e) => {
            return SourcePrecheck {
                summary: format!("⚠ 预检提示：{e}（确认后执行也会失败）"),
                dangerous: false,
                danger_hint: None,
            };
        }
    };
    let stmts = sqlfile::split_script(&file.text, kind);
    let check = sqlfile::inspect_script(&stmts);
    let size_text = sqlfile::human_bytes(file.size_bytes);
    if check.statement_count == 0 {
        return SourcePrecheck {
            summary: format!("⚠ 预检提示：文件大小 {size_text}，未检测到可执行的 SQL 语句"),
            dangerous: false,
            danger_hint: None,
        };
    }
    if check.danger_count == 0 {
        return SourcePrecheck {
            summary: format!(
                "文件预检：{size_text}，共 {} 条语句；未检测到 DROP / TRUNCATE / 无条件 DELETE 等高危语句",
                check.statement_count
            ),
            dangerous: false,
            danger_hint: None,
        };
    }

    let mut summary = format!(
        "文件预检：{size_text}，共 {} 条语句\n⚠ 检测到 {} 条高危语句：",
        check.statement_count, check.danger_count
    );
    for d in check.dangers.iter().take(SOURCE_PRECHECK_MAX_DANGERS) {
        let one_line = d
            .preview
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let short = exec::truncate_log(&one_line, 72);
        summary.push_str(&format!("\n  · 第 {} 行（{}）：{short}", d.line, d.reason));
    }
    if check.danger_count > SOURCE_PRECHECK_MAX_DANGERS {
        summary.push_str(&format!(
            "\n  · 另有 {} 条高危语句未列出",
            check.danger_count - SOURCE_PRECHECK_MAX_DANGERS
        ));
    }
    let first_reason = check
        .dangers
        .first()
        .map(|d| d.reason.as_str())
        .unwrap_or("DROP / TRUNCATE 等");
    let suffix = if check.danger_count > 1 { " 等" } else { "" };
    SourcePrecheck {
        summary,
        dangerous: true,
        danger_hint: Some(format!(
            "文件含 {} 条高危语句（{first_reason}{suffix}），执行后无法恢复且已执行部分不会回滚，请仔细确认。",
            check.danger_count
        )),
    }
}

/// MCP 实例的中文标签（确认卡片/日志前缀用）。
fn mcp_label(kind: McpKind) -> &'static str {
    match kind {
        McpKind::Ssh => "SSH MCP",
        McpKind::Db => "DB MCP",
        McpKind::File => "File MCP",
    }
}

/// 按工具名生成确认弹窗的可读描述（前缀按 kind 取，File MCP 的文件工具
/// 不会误显示成 SSH MCP）。
pub(crate) fn describe_tool(kind: McpKind, name: &str, arguments: &Value, resource: &str) -> String {
    let label = mcp_label(kind);
    match name {
        "exec_ssh" => describe_exec_ssh(arguments, resource),
        "exec_sql" => describe_exec_sql(arguments, resource),
        "export_sql" => describe_export_sql(arguments, resource),
        "source_sql" => describe_source_sql(arguments, resource),
        "bastion_create_session" => {
            let host = arguments.get("host").and_then(Value::as_str).unwrap_or("");
            format!("[{} · 堡垒机 {}] 连接目标主机: {}", label, resource, host)
        }
        "bastion_session_exec" => {
            let sid = arguments
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cmd = arguments
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!(
                "[{} · 堡垒机 {} · 会话 {}] 执行命令: {}",
                label,
                resource,
                sid.chars().take(8).collect::<String>(),
                cmd
            )
        }
        "bastion_close_session" => {
            let sid = arguments
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!(
                "[{} · 堡垒机 {}] 关闭会话: {}",
                label,
                resource,
                sid.chars().take(8).collect::<String>()
            )
        }
        "bastion_upload_file" => {
            let sid = arguments
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let local = arguments
                .get("localPath")
                .and_then(Value::as_str)
                .unwrap_or("");
            let remote = arguments
                .get("remotePath")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!(
                "[{} · 堡垒机 {} · 会话 {}] 上传文件: {} → {}",
                label,
                resource,
                sid.chars().take(8).collect::<String>(),
                local,
                remote
            )
        }
        "bastion_download_file" => {
            let sid = arguments
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let local = arguments
                .get("localPath")
                .and_then(Value::as_str)
                .unwrap_or("");
            let remote = arguments
                .get("remotePath")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!(
                "[{} · 堡垒机 {} · 会话 {}] 下载文件: {} → {}",
                label,
                resource,
                sid.chars().take(8).collect::<String>(),
                remote,
                local
            )
        }
        "upload_file" => {
            let local = arguments
                .get("localPath")
                .and_then(Value::as_str)
                .unwrap_or("");
            let remote = arguments
                .get("remotePath")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("[{} · {}] 上传文件: {} → {}", label, resource, local, remote)
        }
        "download_file" => {
            let local = arguments
                .get("localPath")
                .and_then(Value::as_str)
                .unwrap_or("");
            let remote = arguments
                .get("remotePath")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("[{} · {}] 下载文件: {} → {}", label, resource, remote, local)
        }
        _ => format!("[{} · {}] {}", label, resource, name),
    }
}

/// 把机器清单格式化为给模型看的文本（list_machines 工具输出）。
///
/// 每台一行：`目标名 | user@host:port | 标签`。target 必须与目标名完全一致。
pub(crate) fn format_machines(machines: &[MultiMachine]) -> String {
    let mut out = format!(
        "当前授权机器共 {} 台（工具参数 target 必须与「目标名」完全一致）：\n",
        machines.len()
    );
    for m in machines {
        out.push_str(&format!(
            "- 目标名: {} | {}@{}:{}{}\n",
            m.display_name,
            m.username,
            m.host,
            m.port,
            m.tags
                .as_deref()
                .filter(|t| !t.trim().is_empty())
                .map(|t| format!(" | 标签: {}", t))
            .unwrap_or_default()
    ));
    }
    out
}

/// 把数据库清单格式化为给模型看的文本（list_databases 工具输出）。
///
/// 每个一行：`目标名 | 类型 user@host:port（默认库） | 分组 | [只读]`。target 必须与
/// 目标名完全一致。
pub(crate) fn format_databases(databases: &[MultiDatabase]) -> String {
    let has_ro = databases.iter().any(|d| d.read_only);
    let ro_note = if has_ro {
        "；标记「只读」的连接仅允许只读查询与 export_sql，写操作与 source_sql 会被拒绝"
    } else {
        ""
    };
    let mut out = format!(
        "当前授权数据库连接共 {} 个（工具参数 target 必须与「目标名」完全一致{ro_note}）：\n",
        databases.len()
    );
    for d in databases {
        out.push_str(&format!(
            "- 目标名: {} | {} {}@{}:{}{}{}{}\n",
            d.display_name,
            d.kind,
            d.username,
            d.host,
            d.port,
            d.database
                .as_deref()
                .filter(|db| !db.trim().is_empty())
                .map(|db| format!("（默认库: {}）", db))
                .unwrap_or_default(),
            d.group
                .as_deref()
                .filter(|g| !g.trim().is_empty())
                .map(|g| format!(" | 分组: {}", g))
                .unwrap_or_default(),
            if d.read_only { " | [只读]" } else { "" }
        ));
    }
    out
}

// ===========================================================================
// 工具定义（MCP inputSchema）
// ===========================================================================

/// 把 target 参数写入工具属性（multi 模式专用；target 为 None 时不动）。
///
/// 注意 JSON 对象属性顺序无语义（serde_json 的 Map 默认按 key 排序），
/// 这里只负责写入，不保证位置。
fn insert_target(props: &mut Value, target: Option<&Value>) {
    if let (Some(obj), Some(t)) = (props.as_object_mut(), target) {
        obj.insert("target".into(), t.clone());
    }
}

/// 多机 / 多会话模式的 `target` 参数定义：`type: string`，有可用目标时附 enum
/// （授权目标的展示名）帮助模型精确路由。
///
/// 清单为空（全部被删）时不加 enum——空 enum 是非法 JSON Schema——描述改为
/// `empty_desc`（告知模型无可用的目标，转告用户重新勾选）。
fn multi_target_prop(targets: &[String], desc: String, empty_desc: &str) -> Value {
    if targets.is_empty() {
        return json!({ "type": "string", "description": empty_desc });
    }
    json!({ "type": "string", "description": desc, "enum": targets })
}

/// exec_ssh / bastion_session_exec 的可选 timeoutSeconds 属性（两种工具共用）。
fn timeout_prop() -> Value {
    json!({
        "type": "integer",
        "description": format!(
            "单命令执行超时（秒），默认 {}，最大 {}。长耗时命令（如软件包升级）可适当调大",
            exec::DEFAULT_EXEC_TIMEOUT_SECS,
            exec::MAX_EXEC_TIMEOUT_SECS
        ),
        "minimum": 1,
        "maximum": exec::MAX_EXEC_TIMEOUT_SECS
    })
}

/// 返回该 kind 实例对外暴露的工具定义列表 `{name, description, inputSchema}`。
///
/// - SSH MCP 暴露 `exec_ssh` + `list_files` / `upload_file` / `download_file`（文件
///   级运维，基于 SFTP 短连接）。
/// - DB MCP 暴露 `exec_sql`（若绑定了具体库，描述中注明）。
/// - File MCP 暴露 `list_files` / `upload_file` / `download_file`（基于绑定的文件
///   账号；路径写法随账号协议而异，见 `bound_account_kind`）。
///
/// 按 `resource_mode` 分支：
/// - `"bound"`（默认）：目标由绑定资源决定，工具参数只传 command/sql/path 等。
/// - `"client"`（客户端直连）：目标与凭据由调用方在参数中传入
///   （host/port/username/password），工具描述中注明密码不存储不落日志。
/// - `"multi"`（多机 / 多会话）：SSH 绑定一组会话、DB 勾选一组连接，工具必传
///   `target`（授权目标的展示名，schema 附 enum 约束），另暴露只读
///   `list_machines` / `list_databases` 供模型路由。
/// - `"bastion"`（堡垒机，仅 SSH）：绑定堡垒机会话配置，只暴露 5 个
///   `bastion_*` 会话式工具。
///
/// `machines` / `databases` 是 multi 模式当前的授权目标清单（其它 kind / 模式
/// 忽略；由调用方现算，热切换后立即反映新集合）。`bound_account_kind` 是
/// File MCP 绑定账号的协议（其它 kind 忽略）；None 表示账号取不到，工具描述
/// 退回通用写法。
pub(crate) fn tool_defs(
    kind: McpKind,
    resource_mode: &str,
    bound_source: &str,
    bound_database: Option<&str>,
    machines: &[MultiMachine],
    databases: &[MultiDatabase],
    bound_account_kind: Option<&str>,
) -> Vec<Value> {
    match kind {
        McpKind::Ssh => tool_defs_ssh(resource_mode, bound_source, machines),
        McpKind::Db => tool_defs_db(resource_mode, bound_database, databases),
        McpKind::File => tool_defs_file(bound_account_kind),
    }
}

/// SSH kind 的工具定义（按资源模式分支：bastion / client / multi / bound）。
fn tool_defs_ssh(resource_mode: &str, bound_source: &str, machines: &[MultiMachine]) -> Vec<Value> {
    let client_mode = resource_mode == "client";
    let multi_mode = resource_mode == "multi";

    // 堡垒机模式：只暴露 7 个 bastion_* 工具（以「会话」为单位按需进出
    // 资产主机；exec_ssh / 文件工具不适用于该模式，避免误在堡垒机本机执行）。
    if resource_mode == "bastion" {
        return vec![
            json!({
                "name": "bastion_list_hosts",
                "description": "列出当前 SSH MCP 绑定的堡垒机（如 JumpServer）授权可访问的主机清单\
            （读取登录后的资产菜单回显）。只读操作，无需人工确认。\
            如果清单为空或不含目标，也可直接向 bastion_create_session 传已知的资产 IP / 名称。",
                "inputSchema": { "type": "object", "properties": {}, "required": [] }
            }),
            json!({
                "name": "bastion_create_session",
                "description": "在堡垒机上进入一台目标主机：复用堡垒机的已认证连接开一条会话通道，\
            连接就绪后返回 sessionId（后续 bastion_session_exec / bastion_close_session 使用）。\
            host 为目标主机的资产 IP 或资产名称（可先用 bastion_list_hosts 查看）。\
            若管理员配置了「登录后命令」（如 sudo su -），会自动执行一次，之后 bastion_session_exec \
            的命令都在其上下文（如 root 登录 shell）中执行。\
            复用连接不会重复要求动态口令；会话空闲超过配置时长会被自动回收，届时需重新创建。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "host": { "type": "string", "description": "目标主机的资产 IP 或资产名称" }
                    },
                    "required": ["host"]
                }
            }),
            json!({
                "name": "bastion_session_exec",
                "description": "在 bastion_create_session 建立的会话对应的目标主机上执行一条 shell 命令\
            （非交互），返回标准输出和标准错误的合并文本。输出截断 16KB。\
            执行前需要 X-Term 用户人工确认。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "sessionId": { "type": "string", "description": "bastion_create_session 返回的会话 id" },
                        "command": { "type": "string", "description": "要执行的 shell 命令（单条，非交互）" },
                        "timeoutSeconds": timeout_prop()
                    },
                    "required": ["sessionId", "command"]
                }
            }),
            json!({
                "name": "bastion_close_session",
                "description": "关闭一个不再使用的堡垒机会话（断开到目标主机的连接）。\
            建议任务完成后主动关闭，避免占满堡垒机的并发连接数。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "sessionId": { "type": "string", "description": "bastion_create_session 返回的会话 id" }
                    },
                    "required": ["sessionId"]
                }
            }),
            json!({
                "name": "bastion_list_sessions",
                "description": "列出当前活跃的堡垒机会话（sessionId / 目标主机 / 存活与空闲时长）。\
            只读操作，无需人工确认。",
                "inputSchema": { "type": "object", "properties": {}, "required": [] }
            }),
            json!({
                "name": "bastion_upload_file",
                "description": "把 X-Term 所在主机的一个本地文件上传到会话所在的目标主机。\
            实现方式：在会话 shell 里把文件按 base64 分块写入远端临时文件，再解码到 remotePath 并校验\
            （校验字节数，远端有 sha256sum 时再比对哈希）——因为到目标主机只有 shell 通道，没有 SFTP。\
            会**覆盖**目标路径上已存在的同名文件；目标目录必须已存在且可写。\
            依赖目标机的 base64（coreutils / busybox 自带）。单文件上限 32 MiB，整体超时 15 分钟\
            （受会话通道往返限制，比 SFTP 慢，适合配置、脚本、几 MiB 的二进制）。\
            传输期间该会话不能执行其它命令。\
            执行前需要 X-Term 用户人工确认（会展示完整的本地与远端路径；「完全访问」运行模式除外）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "sessionId": { "type": "string", "description": "bastion_create_session 返回的会话 id" },
                        "localPath": { "type": "string", "description": "X-Term 所在主机的本地文件路径（必须已存在）" },
                        "remotePath": { "type": "string", "description": "目标主机上的目标路径，如 /opt/app/x.bin（父目录需已存在）" }
                    },
                    "required": ["sessionId", "localPath", "remotePath"]
                }
            }),
            json!({
                "name": "bastion_download_file",
                "description": "把会话所在目标主机上的一个文件下载到 X-Term 所在主机。\
            实现方式：在会话 shell 里分块读取远端文件并打印为 base64，读回后逐块核对字节数\
            （远端有 sha256sum 时再比对哈希），全部通过才写到 localPath——因为到目标主机只有 shell 通道，没有 SFTP。\
            会**覆盖** localPath 上已存在的同名文件；本地父目录必须已存在。\
            remotePath 必须是目标主机上的普通文件（不支持目录）。单文件上限 32 MiB，整体超时 15 分钟\
            （受会话通道往返限制，比 SFTP 慢，适合配置、日志、几 MiB 的二进制）。\
            传输期间该会话不能执行其它命令。\
            执行前需要 X-Term 用户人工确认（会展示完整的远端与本地路径；「完全访问」运行模式除外）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "sessionId": { "type": "string", "description": "bastion_create_session 返回的会话 id" },
                        "remotePath": { "type": "string", "description": "目标主机上要下载的文件路径，如 /var/log/app.log（必须是普通文件）" },
                        "localPath": { "type": "string", "description": "X-Term 所在主机的本地保存路径（父目录必须存在；同名文件会被覆盖）" }
                    },
                    "required": ["sessionId", "remotePath", "localPath"]
                }
            }),
        ];
    }

    // 连接参数（client 模式专用）。
    let conn_props = if client_mode {
        json!({
            "host": { "type": "string", "description": "目标服务器 IP 或域名" },
            "port": {
                "type": "integer",
                "description": "SSH 端口，默认 22",
                "minimum": 1,
                "maximum": 65535
            },
            "username": { "type": "string", "description": "登录用户名" },
            "password": {
                "type": "string",
                "description": "登录密码（敏感字段，仅本次调用有效）"
            }
        })
    } else {
        json!({})
    };
    let conn_required = if client_mode {
        vec!["host", "username", "password"]
    } else {
        vec![]
    };
    // 多机模式：target 参数（enum 约束为授权机器的展示名，帮助模型精确路由）。
    // 机器清单为空（全部会话被删）时不加 enum——空 enum 是非法 JSON Schema，
    // 描述改为告知无可机器，模型会转告用户重新勾选。
    let (target_prop, has_target): (Option<Value>, bool) = if multi_mode {
        let names: Vec<String> = machines.iter().map(|m| m.display_name.clone()).collect();
        let desc = format!(
            "目标机器名（必须是用户授权的机器之一，当前可用：{}）。可用 list_machines 查看各机器的地址与标签",
            machines
                .iter()
                .map(|m| format!("{} ({}@{})", m.display_name, m.username, m.host))
                .collect::<Vec<_>>()
                .join("、")
        );
        (
            Some(multi_target_prop(
                &names,
                desc,
                "目标机器名。当前无可用的授权机器（会话可能已被删除），请告知用户到 X-Term 的 MCP 页面重新勾选，不要调用任何工具。",
            )),
            true,
        )
    } else {
        (None, false)
    };

    let mut tools = Vec::with_capacity(5);

    // exec_ssh
    let mut exec_props = conn_props.clone();
    if let Some(obj) = exec_props.as_object_mut() {
        obj.insert(
            "command".into(),
            json!({
                "type": "string",
                "description": "要执行的 shell 命令（单条，非交互）"
            }),
        );
        obj.insert("timeoutSeconds".into(), timeout_prop());
    }
    insert_target(&mut exec_props, target_prop.as_ref());
    let mut exec_required = conn_required.clone();
    exec_required.push("command");
    if has_target {
        exec_required.insert(0, "target");
    }
    // 终端标签页绑定：命令写入用户已打开的终端执行（支持跳板嵌套）。
    let terminal_bound = !client_mode && bound_source == "terminal";
    let exec_desc = if client_mode {
        "在调用方指定的服务器上执行一条 shell 命令（非交互），返回标准输出和标准错误的合并文本。\
目标服务器由参数 host/port/username 指定，password 为登录密码（敏感字段，仅本次调用有效，\
X-Term 不存储、不落日志）。输出截断 16KB。执行前需要 X-Term 用户人工确认。"
    } else if multi_mode {
        "在 target 指定的机器上执行一条 shell 命令（非交互），返回标准输出和标准错误的合并文本。\
target 必须从用户授权的机器中选择（可用 list_machines 查看地址与标签再决定）。\
输出截断 16KB。执行前需要 X-Term 用户人工确认。"
    } else if terminal_bound {
        "在 X-Term 中绑定的**终端标签页**里执行一条 shell 命令（非交互）。\
命令写入该终端 PTY 执行：终端当前在哪个远端主机（含 A→B→C 跳板嵌套），\
命令就在哪个主机上执行，用户可实时看到命令与输出。\
输出截断 16KB。执行前需要 X-Term 用户人工确认。"
    } else {
        "在当前 SSH MCP 绑定的服务器上执行一条 shell 命令（非交互），\
返回标准输出和标准错误的合并文本。输出截断 16KB。\
目标服务器由 X-Term 用户在页面绑定（无需传连接名）。执行前需要 X-Term 用户人工确认。"
    };
    tools.push(json!({
        "name": "exec_ssh",
        "description": exec_desc,
        "inputSchema": {
            "type": "object",
            "properties": exec_props,
            "required": exec_required
        }
    }));

    // 终端标签页绑定：list_files 走 SFTP 短连接、拿不到终端所在的远端主机，不暴露
    // （执行侧同样有兜底拒绝）。上传 / 下载改经 ZMODEM（rz / sz）在终端里完成：
    // 终端当前在哪个主机（含 A→B→C 跳板嵌套），传的就是哪个主机上的文件。
    if terminal_bound {
        tools.push(json!({
            "name": "download_file",
            "description": "把绑定的**终端标签页**当前所在主机上的一个文件下载到 X-Term 所在主机。\
        实现方式：在该终端里执行 sz，由 X-Term 接收（ZMODEM）——终端当前在哪个远端主机\
        （含 A→B→C 跳板嵌套），下载的就是哪个主机上的文件。\
        要求该主机安装了 lrzsz 的 sz。终端标签页必须保持打开；用户能在终端里看到进度并可取消。\
        会**覆盖** localPath 上已存在的同名文件，本地父目录必须已存在。\
        执行前需要 X-Term 用户人工确认（会展示完整的远端与本地路径；「完全访问」运行模式除外）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "remotePath": {
                        "type": "string",
                        "description": "终端当前所在主机上的文件路径（绝对路径），如 /var/log/app.log"
                    },
                    "localPath": {
                        "type": "string",
                        "description": "X-Term 所在主机的本地保存路径（父目录必须存在；同名文件会被覆盖）"
                    }
                },
                "required": ["remotePath", "localPath"]
            }
        }));
        tools.push(json!({
            "name": "upload_file",
            "description": "把 X-Term 所在主机的一个本地文件上传到绑定的**终端标签页**当前所在的主机。\
        实现方式：在该终端里执行 rz，由 X-Term 发送（ZMODEM）——终端当前在哪个远端主机\
        （含 A→B→C 跳板嵌套），文件就传到哪个主机上。\
        要求该主机安装了 lrzsz 的 rz。终端标签页必须保持打开；用户能在终端里看到进度并可取消。\
        remotePath 的父目录必须已存在，会**覆盖**同名文件。\
        执行前需要 X-Term 用户人工确认（会展示完整的本地与远端路径；「完全访问」运行模式除外）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "localPath": {
                        "type": "string",
                        "description": "X-Term 所在主机的本地文件路径（必须已存在）"
                    },
                    "remotePath": {
                        "type": "string",
                        "description": "终端当前所在主机上的目标路径（绝对路径），如 /opt/app/x.bin（父目录需已存在）"
                    }
                },
                "required": ["localPath", "remotePath"]
            }
        }));
        return tools;
    }

    // list_files（只读，免确认）
    let mut list_props = conn_props.clone();
    if let Some(obj) = list_props.as_object_mut() {
        obj.insert(
            "path".into(),
            json!({
                "type": "string",
                "description": "要列举的远端目录绝对路径，如 /home/user、/var/log"
            }),
        );
    }
    insert_target(&mut list_props, target_prop.as_ref());
    let mut list_required = conn_required.clone();
    list_required.push("path");
    if has_target {
        list_required.insert(0, "target");
    }
    let list_desc = if client_mode {
        "列出调用方指定服务器上某目录的内容（基于 SFTP）。\
返回 JSON 数组，元素含 name / isDir / size / modified。\
目标由 host/port/username 指定，password 为登录密码（敏感字段，仅本次调用有效）。\
只读操作，无需人工确认。"
    } else if multi_mode {
        "列出 target 指定机器上某目录的内容（基于 SFTP）。\
返回 JSON 数组，元素含 name / isDir / size / modified。只读操作，无需人工确认。"
    } else {
        "列出当前 SSH MCP 绑定服务器上某目录的内容（基于 SFTP）。\
返回 JSON 数组，元素含 name / isDir / size / modified。只读操作，无需人工确认。"
    };
    tools.push(json!({
        "name": "list_files",
        "description": list_desc,
        "inputSchema": {
            "type": "object",
            "properties": list_props,
            "required": list_required
        }
    }));

    // upload_file（写，需确认）
    let mut up_props = conn_props.clone();
    if let Some(obj) = up_props.as_object_mut() {
        obj.insert(
            "localPath".into(),
            json!({
                "type": "string",
                "description": "X-Term 所在主机的本地文件路径（必须已存在）"
            }),
        );
        obj.insert(
            "remotePath".into(),
            json!({
                "type": "string",
                "description": "远端目标路径（绝对路径）"
            }),
        );
    }
    insert_target(&mut up_props, target_prop.as_ref());
    let mut up_required = conn_required.clone();
    up_required.push("localPath");
    up_required.push("remotePath");
    if has_target {
        up_required.insert(0, "target");
    }
    let up_desc = if client_mode {
        "把 X-Term 所在主机的一个本地文件上传到调用方指定服务器的远端路径（基于 SFTP）。\
目标服务器由 host/port/username 指定，password 为登录密码（敏感字段，仅本次调用有效）。\
单文件超时 5 分钟。执行前需要 X-Term 用户人工确认（「完全访问」运行模式除外）。\
提示：可先用 exec_ssh 配合 shell 命令把内容写入本地文件（如 heredoc），再调用本工具上传。"
    } else if multi_mode {
        "把 X-Term 所在主机的一个本地文件上传到 target 指定机器的远端路径（基于 SFTP）。\
单文件超时 5 分钟。执行前需要 X-Term 用户人工确认（「完全访问」运行模式除外）。\
提示：可先用 exec_ssh 配合 shell 命令把内容写入本地文件（如 heredoc），再调用本工具上传。"
    } else {
        "把 X-Term 所在主机的一个本地文件上传到当前 SSH MCP 绑定服务器的远端路径（基于 SFTP）。\
单文件超时 5 分钟。执行前需要 X-Term 用户人工确认（「完全访问」运行模式除外）。\
提示：可先用 exec_ssh 配合 shell 命令把内容写入本地文件（如 heredoc），再调用本工具上传。"
    };
    tools.push(json!({
        "name": "upload_file",
        "description": up_desc,
        "inputSchema": {
            "type": "object",
            "properties": up_props,
            "required": up_required
        }
    }));

    // download_file（写本地，需确认）
    let mut dl_props = conn_props.clone();
    if let Some(obj) = dl_props.as_object_mut() {
        obj.insert(
            "remotePath".into(),
            json!({
                "type": "string",
                "description": "要下载的远端文件路径（绝对路径）"
            }),
        );
        obj.insert(
            "localPath".into(),
            json!({
                "type": "string",
                "description": "X-Term 所在主机的本地保存路径（父目录必须存在）"
            }),
        );
    }
    insert_target(&mut dl_props, target_prop.as_ref());
    let mut dl_required = conn_required.clone();
    dl_required.push("remotePath");
    dl_required.push("localPath");
    if has_target {
        dl_required.insert(0, "target");
    }
    let dl_desc = if client_mode {
        "从调用方指定服务器下载一个远端文件到 X-Term 所在主机的本地路径（基于 SFTP），\
成功后返回本地路径。目标服务器由 host/port/username 指定，password 为登录密码\
（敏感字段，仅本次调用有效）。单文件超时 5 分钟。执行前需要 X-Term 用户人工确认（「完全访问」运行模式除外）。"
    } else if multi_mode {
        "从 target 指定机器下载一个远端文件到 X-Term 所在主机的本地路径（基于 SFTP），\
成功后返回本地路径。单文件超时 5 分钟。执行前需要 X-Term 用户人工确认（「完全访问」运行模式除外）。"
    } else {
        "从当前 SSH MCP 绑定服务器下载一个远端文件到 X-Term 所在主机的本地路径\
（基于 SFTP），成功后返回本地路径。单文件超时 5 分钟。执行前需要 X-Term 用户人工确认（「完全访问」运行模式除外）。"
    };
    tools.push(json!({
        "name": "download_file",
        "description": dl_desc,
        "inputSchema": {
            "type": "object",
            "properties": dl_props,
            "required": dl_required
        }
    }));

    // list_machines（多机模式专用，只读免确认）：授权机器清单，供模型路由决策。
    if multi_mode {
        tools.push(json!({
            "name": "list_machines",
            "description": format!(
                "列出用户授权的全部机器（目标名 / 地址 / 标签）。当前共 {} 台：{}。\
其余工具的 target 参数必须使用这里列出的「目标名」（完全一致）。只读操作，无需人工确认。",
                machines.len(),
                machines
                    .iter()
                    .map(|m| format!(
                        "{}（{}@{}:{}{}）",
                        m.display_name,
                        m.username,
                        m.host,
                        m.port,
                        m.tags
                            .as_deref()
                            .filter(|t| !t.trim().is_empty())
                            .map(|t| format!("，标签: {}", t))
                            .unwrap_or_default()
                    ))
                    .collect::<Vec<_>>()
                    .join("、")
            ),
            "inputSchema": {
                "type": "object",
                "properties": {},
                "required": []
            }
        }));
    }

    tools
}

/// DB kind 的工具定义（bound / client / multi 三分支）。
///
/// 三种模式都提供 `export_sql` / `source_sql`（SQL 文件导出 / 执行，见
/// [`crate::mcp::exec`]）；多会话模式另含只读 `list_databases`。
fn tool_defs_db(
    resource_mode: &str,
    bound_database: Option<&str>,
    databases: &[MultiDatabase],
) -> Vec<Value> {
    let client_mode = resource_mode == "client";
    let multi_mode = resource_mode == "multi";
    // 多会话模式：授权连接的目标名（target 枚举）与清单摘要（描述用）。
    let names: Vec<String> = databases.iter().map(|d| d.display_name.clone()).collect();
    let summary: String = databases
        .iter()
        .map(|d| {
            format!(
                "{} ({} {}@{}:{}{})",
                d.display_name,
                d.kind,
                d.username,
                d.host,
                d.port,
                if d.read_only { ", 只读" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join("、");
    let mut tools = Vec::new();
    // 多会话模式：勾选一组连接授权给外部 AI，exec_sql 按 target 路由到其中之一；
    // 另暴露只读 list_databases（连接清单）供模型路由决策。
    if resource_mode == "multi" {
        let target = multi_target_prop(
            &names,
            format!(
                "目标数据库连接名（必须是用户授权的连接之一，当前可用：{summary}）。可用 list_databases 查看各连接的类型、地址、默认库与只读标记"
            ),
            "目标数据库连接名。当前无可用的授权连接（可能已被删除），请告知用户到 X-Term 的 MCP 页面重新勾选，不要调用任何工具。",
        );
        tools.push(json!({
                "name": "exec_sql",
                "description": "\
            在 target 指定的数据库上执行 SQL（MySQL / PostgreSQL，按该连接的类型），返回结果表格文本。\
            target 必须从用户授权的连接中选择（可用 list_databases 查看类型 / 地址 / 默认库 / 只读状态再决定）。\
            被标记为「只读」的连接只允许只读查询，任何写操作都会被直接拒绝。\
            单次调用只落在一个 target 上：跨库联查时分别查询各个 target、由你在中间做关联；\
            把数据从一个库搬到另一个库时，先在源库查询或 export_sql，再对目标库写入。\
            database 可选，传则覆盖该连接的默认库。执行前需要 X-Term 用户人工确认。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "target": target,
                        "database": {
                            "type": "string",
                            "description": "默认数据库（可选）。传则覆盖该连接的默认库；省略则用连接自身的默认库，SQL 也可直接带限定名"
                        },
                        "sql": { "type": "string", "description": "要执行的 SQL 语句" },
                        "limit": {
                            "type": "integer",
                            "description": "返回行数上限，默认 100（最大 1000，超出按 1000 处理）",
                            "minimum": 1,
                            "maximum": 1000
                        }
                    },
                    "required": ["target", "sql"]
                }
            }));
        tools.push(json!({
                "name": "list_databases",
                "description": format!(
                    "列出用户授权的全部数据库连接（目标名 / 类型 / 地址 / 用户 / 默认库 / 分组）。当前共 {} 个：{summary}。\
        其余工具的 target 参数必须使用这里列出的「目标名」（完全一致）。只读操作，无需人工确认。",
                    databases.len(),
                ),
                "inputSchema": { "type": "object", "properties": {}, "required": [] }
        }));
    }
    if client_mode {
        // client 模式的连接参数（与 export_sql / source_sql 共用同一份定义）。
        let mut props = client_db_conn_props();
        props.insert(
            "database".into(),
            json!({
                "type": "string",
                "description": "默认数据库（可选，省略则 SQL 需带限定名）"
            }),
        );
        props.insert(
            "sql".into(),
            json!({ "type": "string", "description": "要执行的 SQL 语句" }),
        );
        props.insert(
            "limit".into(),
            json!({
                "type": "integer",
                "description": "返回行数上限，默认 100（最大 1000，超出按 1000 处理）",
                "minimum": 1,
                "maximum": 1000
            }),
        );
        tools.push(json!({
            "name": "exec_sql",
            "description": "在调用方指定的数据库服务器（MySQL / PostgreSQL）上执行 SQL，返回结果表格文本。\
        目标数据库由参数 host/port/username 指定，password 为连接密码（敏感字段，仅本次调用有效，\
        X-Term 不存储、不落日志）。dbKind 指定数据库类型（mysql/postgres，默认 mysql）；\
        database 可选，传则作为默认库。\
        执行前需要 X-Term 用户人工确认。",
            "inputSchema": {
                "type": "object",
                "properties": props,
                "required": ["host", "username", "password", "sql"]
            }
        }));
    } else {
        let db_hint = match bound_database {
            Some(db) => format!("当前绑定的数据库为「{}」，SQL 将在此库上执行。", db),
            None => "目标数据库由 X-Term 用户在页面绑定（无需传连接名）。".to_string(),
        };
        tools.push(json!({
            "name": "exec_sql",
            "description": format!(
                "在当前 DB MCP 绑定的数据库（MySQL / PostgreSQL，按绑定连接的类型）上执行 SQL，返回结果表格文本。{}\
        执行前需要 X-Term 用户人工确认。",
                db_hint
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": { "type": "string", "description": "要执行的 SQL 语句" },
                    "limit": {
                        "type": "integer",
                        "description": "返回行数上限，默认 100（最大 1000，超出按 1000 处理）",
                        "minimum": 1,
                        "maximum": 1000
                    }
                },
                "required": ["sql"]
            }
        }));
    }

    // SQL 文件导出 / 执行：三种模式都提供（目标参数与 exec_sql 同构）。
    let target = DbFileTarget::new(client_mode, multi_mode, &names, &summary);
    tools.push(export_sql_tool(&target));
    tools.push(source_sql_tool(&target));
    tools
}

/// client 模式的连接参数：host / port / username / password / dbKind
/// （exec_sql / export_sql / source_sql 共用同一份定义）。
fn client_db_conn_props() -> serde_json::Map<String, Value> {
    let mut props = serde_json::Map::new();
    props.insert(
        "host".into(),
        json!({
            "type": "string",
            "description": "目标数据库服务器 IP 或域名"
        }),
    );
    props.insert(
        "port".into(),
        json!({
            "type": "integer",
            "description": "数据库端口（MySQL 默认 3306，PostgreSQL 默认 5432）",
            "minimum": 1,
            "maximum": 65535
        }),
    );
    props.insert(
        "username".into(),
        json!({ "type": "string", "description": "连接用户名" }),
    );
    props.insert(
        "password".into(),
        json!({
            "type": "string",
            "description": "连接密码（敏感字段，仅本次调用有效）"
        }),
    );
    props.insert(
        "dbKind".into(),
        json!({
            "type": "string",
            "enum": ["mysql", "postgres"],
            "description": "数据库类型，默认 mysql"
        }),
    );
    props
}

/// export_sql / source_sql 共用的「连到哪个库」参数，与 exec_sql 同构：multi 模式
/// 必传 `target`（授权连接的展示名）+ 可选 `database`；client 模式传连接参数 +
/// 可选 `database`；bound 模式不需要（目标由绑定决定）。
struct DbFileTarget {
    /// 目标 / 连接参数（直接并入工具的 `properties`）。
    props: serde_json::Map<String, Value>,
    /// 对应的必填项。
    required: Vec<&'static str>,
    /// 工具描述里「哪个库」的说法。
    where_desc: &'static str,
}

impl DbFileTarget {
    fn new(client_mode: bool, multi_mode: bool, names: &[String], summary: &str) -> Self {
        let database_prop = json!({
            "type": "string",
            "description": "默认数据库（可选）。传则覆盖连接的默认库；省略则用连接自身的默认库"
        });
        if multi_mode {
            let mut props = serde_json::Map::new();
            props.insert(
                "target".into(),
                multi_target_prop(
                    names,
                    format!(
                        "目标数据库连接名（必须是用户授权的连接之一，当前可用：{summary}）。可用 list_databases 查看各连接的类型、地址与默认库"
                    ),
                    "目标数据库连接名。当前无可用的授权连接（可能已被删除），请告知用户到 X-Term 的 MCP 页面重新勾选，不要调用任何工具。",
                ),
            );
            props.insert("database".into(), database_prop);
            Self {
                props,
                required: vec!["target"],
                where_desc: "target 指定的连接",
            }
        } else if client_mode {
            let mut props = client_db_conn_props();
            props.insert("database".into(), database_prop);
            Self {
                props,
                required: vec!["host", "username", "password"],
                where_desc: "调用方指定的数据库服务器",
            }
        } else {
            Self {
                props: serde_json::Map::new(),
                required: Vec::new(),
                where_desc: "当前 DB MCP 绑定的数据库",
            }
        }
    }

    /// 把工具自己的参数与目标参数合成 `inputSchema`。
    fn schema(&self, mut own: serde_json::Map<String, Value>, own_required: &[&str]) -> Value {
        let mut required: Vec<Value> = own_required.iter().map(|r| json!(r)).collect();
        required.extend(self.required.iter().map(|r| json!(r)));
        own.extend(self.props.iter().map(|(k, v)| (k.clone(), v.clone())));
        json!({ "type": "object", "properties": own, "required": required })
    }
}

/// 本地路径参数（两个文件工具共用）。
fn local_path_prop(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

/// `export_sql` 的工具定义。
fn export_sql_tool(target: &DbFileTarget) -> Value {
    let mut props = serde_json::Map::new();
    props.insert(
        "table".into(),
        json!({
            "type": "string",
            "description": "要导出的单张表（与 tables / allTables / sql 四选一）。可带限定名：MySQL `db.table`、PostgreSQL `schema.table`"
        }),
    );
    props.insert(
        "tables".into(),
        json!({
            "type": "array",
            "items": { "type": "string" },
            "description": "要导出的多张表数组（与 table / allTables / sql 四选一）：一次性写进同一个 SQL 文件（视图自动排在表后，PG 外键统一在数据后添加）。不支持 where"
        }),
    );
    props.insert(
        "allTables".into(),
        json!({
            "type": "boolean",
            "description": "设为 true 时导出当前库（或 database 指定库）下的全部表与视图到同一个 SQL 文件（与 table / tables / sql 四选一）。不支持 where"
        }),
    );
    props.insert(
        "sql".into(),
        json!({
            "type": "string",
            "description": "与 table / tables / allTables 四选一：导出一条只读查询的结果，结果行写成 INSERT INTO insertInto"
        }),
    );
    props.insert(
        "insertInto".into(),
        json!({
            "type": "string",
            "description": "sql 模式必填：INSERT 的目标表名（不带库前缀，导入时落在目标库的当前库）"
        }),
    );
    props.insert(
        "where".into(),
        json!({
            "type": "string",
            "description": "可选（仅 table 单表模式）：行过滤条件，如 \"status = 1 AND created_at >= '2026-01-01'\"（带不带 WHERE 关键字都可以）。大表请用它分批导出"
        }),
    );
    props.insert(
        "withDdl".into(),
        json!({
            "type": "boolean",
            "description": "表模式（table / tables / allTables）：附带建表语句（默认连带 DROP TABLE/VIEW IF EXISTS，可由 dropTable 关闭），默认 true"
        }),
    );
    props.insert(
        "dropTable".into(),
        json!({
            "type": "boolean",
            "description": "表模式且 withDdl=true 时：是否在建表前写入 DROP TABLE/VIEW IF EXISTS，默认 true；false = 不写 DROP，目标库已有同名表时会报错而不是覆盖"
        }),
    );
    props.insert(
        "withData".into(),
        json!({
            "type": "boolean",
            "description": "导出数据行（INSERT），默认 true；false = 仅导出结构"
        }),
    );
    props.insert(
        "localPath".into(),
        local_path_prop(
            "X-Term 所在主机上的本地文件路径（.sql）。父目录必须存在；同名文件会被覆盖",
        ),
    );
    json!({
        "name": "export_sql",
        "description": format!(
            "把{}的单张表、多张表、整库或一条查询的结果导出为 X-Term 所在主机上的本地 SQL 文件，\
            可再用 source_sql 导入另一个库。table / tables / allTables / sql 四选一：table 导出单表（支持 where 过滤或分批）；\
            tables 一次导出多张表到同一个文件；allTables=true 导出整库全部表与视图；\
            sql 导出任意只读查询的结果（需配合 insertInto 指定目标表名），适合把加工后的数据搬到另一个库。\
            流式写出，不受 exec_sql 的 1000 行限制；文件方言与来源库一致，跨方言时建表语句需要你改写。\
            导出本身是只读操作，但会写本机文件：默认需要 X-Term 用户人工确认（卡片显示完整本地路径）；仅在「完全访问」运行模式下自动执行。最长 10 分钟。",
            target.where_desc
        ),
        "inputSchema": target.schema(props, &["localPath"])
    })
}

/// `source_sql` 的工具定义。
fn source_sql_tool(target: &DbFileTarget) -> Value {
    let mut props = serde_json::Map::new();
    props.insert(
        "localPath".into(),
        local_path_prop(
            "X-Term 所在主机上的本地 SQL 文件路径（如 export_sql 导出的文件）。必须是 UTF-8 编码，最大 512 MB",
        ),
    );
    props.insert(
        "timeoutSeconds".into(),
        json!({
            "type": "integer",
            "description": "整体超时（秒），默认 600，最大 3600",
            "minimum": 1,
            "maximum": exec::MAX_SOURCE_TIMEOUT_SECS
        }),
    );
    json!({
        "name": "source_sql",
        "description": format!(
            "执行 X-Term 所在主机上的一个本地 SQL 文件（source）：按{}的方言切分语句，\
            在同一条连接上顺序执行（文件里的 SET / 事务在语句之间保持），首条出错的语句即停止并报告行号，\
            之前执行的语句不会回滚。用于导入 export_sql 导出的文件；多会话模式下被标记为「只读」的连接不允许调用。\
            文件里的全部 SQL 都会被执行，且读取的是本机任意路径：默认需要 X-Term 用户人工确认（卡片显示完整本地路径与预检摘要）；仅在「完全访问」运行模式下自动执行。",
            target.where_desc
        ),
        "inputSchema": target.schema(props, &["localPath"])
    })
}

/// 绑定账号协议对应的说明（工具描述用）。各协议的路径写法不同：S3 是对象 key，
/// FTP 是绝对路径，SMB / NFS 是共享 / 导出内的相对路径——描述里说清楚，模型
/// 才不会把 S3 的 key 写法套到 FTP 账号上。
struct FileKindHint {
    /// 存储的叫法（"S3 存储桶" / "SMB 共享"…）。
    store: &'static str,
    /// 单个条目的叫法（S3 叫"对象"，其余叫"文件"）。
    item: &'static str,
    /// list_files 列的是"某前缀"还是"某目录"下的内容。
    scope: &'static str,
    /// list_files 的 path 写法。
    list_path: &'static str,
    /// upload_file 的 remotePath 写法。
    upload_path: &'static str,
    /// download_file 的 remotePath 写法。
    download_path: &'static str,
}

/// 取协议对应的说明；未知协议（含取不到账号的情况）用通用写法。
fn file_kind_hint(kind: &str) -> FileKindHint {
    match kind {
        "s3" => FileKindHint {
            store: "S3 存储桶",
            item: "对象",
            scope: "前缀",
            list_path: "对象 key 前缀（目录），以 `/` 结尾，如 logs/、backup/2024/。传空串表示 bucket 根。",
            upload_path: "S3 对象 key（目标路径），如 logs/app.log",
            download_path: "要下载的 S3 对象 key",
        },
        "ftp" | "ftps" => FileKindHint {
            store: "FTP 服务器",
            item: "文件",
            scope: "目录",
            list_path: "服务器上的绝对路径（目录），如 /home/user、/var/log。",
            upload_path: "目标路径：服务器上的绝对路径，如 /home/user/app.log",
            download_path: "要下载的服务器上的绝对路径，如 /home/user/app.log",
        },
        "smb" => FileKindHint {
            store: "SMB 共享",
            item: "文件",
            scope: "目录",
            list_path: "共享内的相对路径（目录），根为空串，如 backup/2024。",
            upload_path: "目标路径：共享内的相对路径（根为空串），如 backup/app.log",
            download_path: "要下载的共享内相对路径（根为空串），如 backup/app.log",
        },
        "nfs" => FileKindHint {
            store: "NFS 导出",
            item: "文件",
            scope: "目录",
            list_path: "导出内的相对路径（目录），根为空串，如 data/logs。",
            upload_path: "目标路径：导出内的相对路径（根为空串），如 data/app.log",
            download_path: "要下载的导出内相对路径（根为空串），如 data/app.log",
        },
        _ => FileKindHint {
            store: "文件存储",
            item: "文件",
            scope: "目录",
            list_path: "远端目录路径。",
            upload_path: "远端目标路径",
            download_path: "要下载的远端文件路径",
        },
    }
}

/// File kind 的工具定义（绑定文件账号，仅 bound 模式）。
///
/// `bound_kind` 是绑定账号的协议（s3 / ftp / ftps / smb / nfs）：工具集不随协议
/// 变，描述里的路径写法随协议变；None（账号已删除）时用通用描述。
fn tool_defs_file(bound_kind: Option<&str>) -> Vec<Value> {
    let h = file_kind_hint(bound_kind.unwrap_or(""));
    vec![
        json!({
            "name": "list_files",
            "description": format!(
                "列出当前 File MCP 绑定的{}中某{}下的内容。\
        返回 JSON 数组，元素含 name / isDir / size / modified。只读操作，无需人工确认。\
        目标账号由 X-Term 用户在页面绑定（无需传连接信息）。",
                h.store, h.scope
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": h.list_path
                    }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "upload_file",
            "description": format!(
                "把 X-Term 所在主机的一个本地文件上传到当前 File MCP 绑定的{}。\
        单文件超时 5 分钟。执行前需要 X-Term 用户人工确认（「完全访问」运行模式除外）。\
        提示：可先用 exec_ssh 配合 shell 命令把内容写入本地文件（如 heredoc），再调用本工具上传。",
                h.store
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "localPath": {
                        "type": "string",
                        "description": "X-Term 所在主机的本地文件路径（必须已存在）"
                    },
                    "remotePath": {
                        "type": "string",
                        "description": h.upload_path
                    }
                },
                "required": ["localPath", "remotePath"]
            }
        }),
        json!({
            "name": "download_file",
            "description": format!(
                "从当前 File MCP 绑定的{}下载一个{}到 X-Term 所在主机的本地路径，\
        成功后返回本地路径。单文件超时 5 分钟。执行前需要 X-Term 用户人工确认（「完全访问」运行模式除外）。",
                h.store, h.item
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "remotePath": {
                        "type": "string",
                        "description": h.download_path
                    },
                    "localPath": {
                        "type": "string",
                        "description": "X-Term 所在主机的本地保存路径（父目录必须存在）"
                    }
                },
                "required": ["remotePath", "localPath"]
            }
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 取某协议下三个工具的定义，按工具名索引。
    fn file_tool(kind: Option<&str>, name: &str) -> Value {
        tool_defs_file(kind)
            .into_iter()
            .find(|t| t["name"] == json!(name))
            .expect("File MCP 应包含该工具")
    }

    /// 本地技能工具：三个 kind 通用、只读；日志详情带技能名 / 过滤词 / 文件路径。
    #[test]
    fn skill_tools_are_universal_and_readonly() {
        for kind in [McpKind::Ssh, McpKind::Db, McpKind::File] {
            assert!(kind_supports_tool(kind, "list_skills"));
            assert!(kind_supports_tool(kind, "load_skill"));
        }
        assert!(is_skill_tool("load_skill"));
        assert!(!is_skill_tool("exec_ssh"));
        assert!(is_readonly_tool("list_skills") && is_readonly_tool("load_skill"));

        assert_eq!(readonly_detail("list_skills", &json!({})), "列出本地技能目录");
        assert_eq!(
            readonly_detail("list_skills", &json!({ "query": " sql " })),
            "列出本地技能目录: sql"
        );
        assert_eq!(
            readonly_detail("load_skill", &json!({ "name": "hack" })),
            "加载本地技能: hack"
        );
        assert_eq!(
            readonly_detail("load_skill", &json!({ "name": "hack", "file": "./RED_TEAM.md" })),
            "加载本地技能文件: hack/./RED_TEAM.md"
        );
    }

    /// File MCP 的工具集不随账号协议变；描述里的路径写法随协议变。
    #[test]
    fn file_tool_defs_follow_bound_account_kind() {
        for kind in [Some("s3"), Some("ftp"), Some("smb"), None] {
            let names: Vec<String> = tool_defs_file(kind)
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(names, ["list_files", "upload_file", "download_file"]);
        }

        // FTP：绝对路径，存储叫"服务器"。
        let list = file_tool(Some("ftp"), "list_files");
        assert!(list["description"].as_str().unwrap().contains("FTP 服务器"));
        assert!(
            list["inputSchema"]["properties"]["path"]["description"]
                .as_str()
                .unwrap()
                .contains("绝对路径")
        );
        let up = file_tool(Some("ftp"), "upload_file");
        assert!(
            up["inputSchema"]["properties"]["remotePath"]["description"]
                .as_str()
                .unwrap()
                .contains("绝对路径")
        );

        // SMB：共享内相对路径。
        let dl = file_tool(Some("smb"), "download_file");
        assert!(
            dl["inputSchema"]["properties"]["remotePath"]["description"]
                .as_str()
                .unwrap()
                .contains("共享内")
        );

        // 绑定的账号已删除（取不到协议）：退回通用描述，工具照常可用。
        let unknown = file_tool(None, "upload_file");
        assert!(
            unknown["description"]
                .as_str()
                .unwrap()
                .contains("文件存储")
        );
    }

    /// 多会话模式（DB + multi）用的两个连接：一个 MySQL 带默认库，一个 PostgreSQL
    /// 无默认库、有分组。
    fn sample_databases() -> Vec<MultiDatabase> {
        vec![
            MultiDatabase {
                display_name: "订单库".into(),
                id: "p-a".into(),
                name: "订单库".into(),
                kind: "mysql".into(),
                host: "10.0.0.1".into(),
                port: 3306,
                username: "app".into(),
                database: Some("order".into()),
                group: None,
                read_only: false,
            },
            MultiDatabase {
                display_name: "用户库".into(),
                id: "p-b".into(),
                name: "用户库".into(),
                kind: "postgres".into(),
                host: "10.0.0.2".into(),
                port: 5432,
                username: "app".into(),
                database: None,
                group: Some("生产".into()),
                read_only: true,
            },
        ]
    }

    /// 多会话模式：exec_sql 必传 target（enum 约束为勾选连接的展示名），另暴露
    /// 只读 list_databases；绑定 / 直连模式既没有 target 也不暴露 list_databases。
    #[test]
    fn db_multi_tool_defs_require_target_and_list_databases() {
        let databases = sample_databases();
        let tool = |mode: &str, dbs: &[MultiDatabase], name: &str| {
            tool_defs_db(mode, None, dbs)
                .into_iter()
                .find(|t| t["name"] == json!(name))
        };

        let exec = tool("multi", &databases, "exec_sql").expect("多会话模式应有 exec_sql");
        let schema = &exec["inputSchema"];
        assert_eq!(schema["required"], json!(["target", "sql"]));
        assert_eq!(
            schema["properties"]["target"]["enum"],
            json!(["订单库", "用户库"])
        );
        // database 为可选参数（覆盖连接的默认库），不在 required 里。
        assert!(schema["properties"]["database"].is_object());

        let list =
            tool("multi", &databases, "list_databases").expect("多会话模式应有 list_databases");
        assert!(list["description"]
            .as_str()
            .unwrap()
            .contains("当前共 2 个"));
        assert!(kind_supports_tool(McpKind::Db, "list_databases"));
        assert!(is_readonly_tool("list_databases"));

        for mode in ["bound", "client"] {
            assert!(tool(mode, &[], "list_databases").is_none());
            let exec = tool(mode, &[], "exec_sql").unwrap();
            assert!(exec["inputSchema"]["properties"].get("target").is_none());
        }

        // 勾选的连接全部被删：target 不带 enum（空 enum 是非法 JSON Schema），
        // 描述改为提示模型转告用户重新勾选。
        let exec = tool("multi", &[], "exec_sql").unwrap();
        let target = &exec["inputSchema"]["properties"]["target"];
        assert!(target.get("enum").is_none());
        assert!(target["description"].as_str().unwrap().contains("重新勾选"));
    }

    /// list_databases 的输出：每个连接一行，带类型 / 地址 / 默认库 / 分组 / 只读标记，供模型路由。
    #[test]
    fn format_databases_lists_kind_address_db_and_group() {
        let out = format_databases(&sample_databases());
        assert!(out.contains("当前授权数据库连接共 2 个"));
        assert!(out.contains("标记「只读」的连接仅允许只读查询与 export_sql"));
        assert!(out.contains("目标名: 订单库 | mysql app@10.0.0.1:3306（默认库: order）\n"));
        assert!(out.contains("目标名: 用户库 | postgres app@10.0.0.2:5432 | 分组: 生产 | [只读]\n"));
    }

    /// SQL 文件工具（export_sql / source_sql）三种模式都提供；「连到哪个库」的参数
    /// 与 exec_sql 同构（multi 必传 target、client 传连接参数、bound 不需要），且都
    /// 必填 localPath。
    #[test]
    fn db_file_tools_follow_mode() {
        let find = |mode: &str, name: &str| {
            tool_defs_db(mode, None, &sample_databases())
                .into_iter()
                .find(|t| t["name"] == json!(name))
        };
        for name in ["export_sql", "source_sql"] {
            assert!(kind_supports_tool(McpKind::Db, name));
            for mode in ["bound", "client", "multi"] {
                let tool = find(mode, name).unwrap_or_else(|| panic!("{mode} 应有 {name}"));
                let schema = &tool["inputSchema"];
                assert!(
                    schema["required"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("localPath")),
                    "{mode}/{name}: {}",
                    schema["required"]
                );
                assert!(schema["properties"]["localPath"].is_object());
                assert!(
                    tool["description"]
                        .as_str()
                        .unwrap()
                        .contains("默认需要 X-Term 用户人工确认")
                        && tool["description"]
                            .as_str()
                            .unwrap()
                            .contains("「完全访问」运行模式下自动执行"),
                    "{mode}/{name} 的描述要说明默认强制确认与完全访问例外"
                );
            }
        }

        // multi：必传 target（enum = 勾选连接的展示名）。
        let export = find("multi", "export_sql").unwrap();
        assert_eq!(
            export["inputSchema"]["properties"]["target"]["enum"],
            json!(["订单库", "用户库"])
        );
        assert_eq!(
            export["inputSchema"]["required"],
            json!(["localPath", "target"])
        );
        // client：连接参数必填。
        let source = find("client", "source_sql").unwrap();
        assert_eq!(
            source["inputSchema"]["required"],
            json!(["localPath", "host", "username", "password"])
        );
        assert_eq!(
            source["inputSchema"]["properties"]["port"]["maximum"],
            65535
        );
        assert_eq!(
            source["inputSchema"]["properties"]["timeoutSeconds"]["maximum"],
            3600
        );
        // bound：只有 localPath。
        assert_eq!(
            find("bound", "source_sql").unwrap()["inputSchema"]["required"],
            json!(["localPath"])
        );
        // exec_sql 在 client 模式下的连接参数与文件工具同构（共用同一份定义）。
        let exec = find("client", "exec_sql").unwrap();
        assert_eq!(
            exec["inputSchema"]["required"],
            json!(["host", "username", "password", "sql"])
        );
        assert_eq!(
            exec["inputSchema"]["properties"]["port"]["description"],
            source["inputSchema"]["properties"]["port"]["description"]
        );

        // 确认卡片与日志文案带完整的本地路径。
        let args = json!({ "table": "orders", "localPath": "D:\\tmp\\orders.sql" });
        assert_eq!(
            describe_tool(McpKind::Db, "export_sql", &args, "db1"),
            "[DB MCP · db1] 导出表 orders → 本地文件 D:\\tmp\\orders.sql"
        );
        assert_eq!(
            describe_tool(McpKind::Db, "source_sql", &args, "db1"),
            "[DB MCP · db1] 执行本地 SQL 文件: D:\\tmp\\orders.sql（文件里的全部语句）"
        );
        assert_eq!(
            exec_detail_for("export_sql", &args),
            "表 orders → D:\\tmp\\orders.sql"
        );
        assert_eq!(
            exec_detail_for("source_sql", &args),
            "执行 SQL 文件: D:\\tmp\\orders.sql"
        );
        // export_sql 暴露 dropTable / tables / allTables 参数；确认卡片带过滤条件 / 多表摘要。
        assert!(export["inputSchema"]["properties"]["dropTable"].is_object());
        assert!(export["inputSchema"]["properties"]["tables"].is_object());
        assert!(export["inputSchema"]["properties"]["allTables"].is_object());
        let with_where = json!({
            "table": "orders",
            "where": "status = 1",
            "localPath": "D:\\tmp\\orders.sql"
        });
        assert_eq!(
            describe_tool(McpKind::Db, "export_sql", &with_where, "db1"),
            "[DB MCP · db1] 导出表 orders（过滤: status = 1） → 本地文件 D:\\tmp\\orders.sql"
        );
        let multi = json!({
            "tables": ["users", "orders", "items", "logs"],
            "localPath": "/tmp/all.sql"
        });
        assert_eq!(
            describe_tool(McpKind::Db, "export_sql", &multi, "db1"),
            "[DB MCP · db1] 导出 4 张表（users、orders、items 等） → 本地文件 /tmp/all.sql"
        );
        let all = json!({
            "allTables": true,
            "database": "shop",
            "localPath": "/tmp/shop.sql"
        });
        assert_eq!(
            describe_tool(McpKind::Db, "export_sql", &all, "db1"),
            "[DB MCP · db1] 导出库 shop 的全部表 → 本地文件 /tmp/shop.sql"
        );
        let query =
            json!({ "sql": "SELECT id FROM t", "insertInto": "t2", "localPath": "/tmp/q.sql" });
        assert_eq!(
            describe_tool(McpKind::Db, "export_sql", &query, "db1"),
            "[DB MCP · db1] 导出查询结果 → 表 t2（查询: SELECT id FROM t） → 本地文件 /tmp/q.sql"
        );
    }

    /// `source_sql` 审批前预检：统计大小与语句数、标出高危语句并设 dangerous；
    /// 文件缺失 / 非 UTF-8 / 空文件都只给出本地提示文案，不报错短路。
    #[test]
    fn precheck_source_sql_summarizes_and_flags_dangers() {
        let dir = std::env::temp_dir().join(format!("xterm-precheck-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1) 普通文件（无高危语句）
        let safe_path = dir.join("safe.sql");
        std::fs::write(&safe_path, "INSERT INTO t VALUES (1);\nINSERT INTO t VALUES (2);\n").unwrap();
        let p = precheck_source_sql(safe_path.to_str().unwrap(), "mysql");
        assert!(!p.dangerous);
        assert!(p.danger_hint.is_none());
        assert!(p.summary.contains("共 2 条语句"), "{}", p.summary);
        assert!(p.summary.contains("未检测到"), "{}", p.summary);

        // 2) 含多条高危语句：列前 3 条 + 计数 + dangerous=true
        let danger_path = dir.join("danger.sql");
        std::fs::write(
            &danger_path,
            "DROP TABLE a;\nTRUNCATE TABLE b;\nDELETE FROM c;\nDROP TABLE d;\n",
        )
        .unwrap();
        let p = precheck_source_sql(danger_path.to_str().unwrap(), "mysql");
        assert!(p.dangerous);
        assert!(p.danger_hint.as_deref().unwrap_or("").contains("4 条高危语句"));
        assert!(p.summary.contains("检测到 4 条高危语句"), "{}", p.summary);
        assert!(p.summary.contains("另有 1 条高危语句未列出"), "{}", p.summary);

        // 3) 非 UTF-8 与不存在路径：给出预检提示而不是 panic / 错误
        let bad_utf8 = dir.join("gbk.sql");
        std::fs::write(&bad_utf8, [0x80u8, 0x81, 0xff]).unwrap();
        let p = precheck_source_sql(bad_utf8.to_str().unwrap(), "mysql");
        assert!(!p.dangerous);
        assert!(p.summary.contains("UTF-8"), "{}", p.summary);

        let missing = dir.join("nope.sql");
        let p = precheck_source_sql(missing.to_str().unwrap(), "mysql");
        assert!(!p.dangerous);
        assert!(p.summary.contains("无法读取"), "{}", p.summary);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
