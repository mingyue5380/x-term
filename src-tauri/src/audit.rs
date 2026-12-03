//! 日志审计：把"谁在什么时候对什么做了什么、结果如何"写进本机的
//! `audit_events` 表（只追加）。
//!
//! 记录入口只有 [`record`] 一个：按设置里的分类开关过滤，截断并打码后把插入
//! 放到阻塞线程池。**审计失败只打日志，绝不影响被审计的操作本身**。
//! 查询 / 导出 / 清空以及终端输出日志文件的浏览见 [`crate::commands::audit`]。
//!
//! # 留存策略
//!
//! 审计表是明文落盘的，而命令、SQL、工具参数里常带明文密码（`mysql -pxxx`、
//! `INSERT INTO user(...)` 的字面量）。所以不全量留存：
//! - 摘要最多 [`SUMMARY_MAX_CHARS`] 个字符，详情里每段文本最多
//!   [`DETAIL_TEXT_MAX_CHARS`] 个字符（与 MCP 执行日志的取舍一致）；
//! - 参数里名为 password / token / secret 等的字段一律打码（见 [`redact`]）。
//!
//! 审计记录只在本机留存：不进加密备份，也不随配置同步。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use serde_json::Value;

use crate::state::AppState;
use crate::storage::audit_repo::{self, NewAuditEvent};

/// 分类名（即 `audit_events.category`，与设置里的开关一一对应）。
pub mod category {
    /// AI 助手的工具调用。
    pub const AI_TOOL: &str = "ai_tool";
    /// 外部客户端经 MCP 服务端发起的调用。
    pub const MCP: &str = "mcp";
    /// 终端里执行的命令。
    pub const TERMINAL: &str = "terminal";
    /// SQL 控制台里执行的语句。
    pub const SQL: &str = "sql";
    /// 安全相关事件（保险库、凭据、连接、传输、备份、设置变更）。
    pub const SECURITY: &str = "security";
}

/// 审批方式（`approval` 字段的取值）。
pub mod approval {
    /// 人工确认后执行。
    pub const MANUAL: &str = "manual";
    /// 自动放行（运行模式为自动 / 完全访问，或命中白名单）。
    pub const AUTO: &str = "auto";
    /// 用户拒绝。
    pub const REJECTED: &str = "rejected";
    /// 等待确认超时。
    pub const TIMEOUT: &str = "timeout";
    /// 等待被取消（请求终止 / 通道关闭）。
    pub const CANCELLED: &str = "cancelled";
    /// 未进入确认阶段即被策略拦截（SQL 模式、只读拦截、重复调用守卫等）。
    pub const BLOCKED: &str = "blocked";
}

/// 摘要保留的最大字符数。
pub const SUMMARY_MAX_CHARS: usize = 200;
/// 详情里每段文本（命令 / SQL / 参数 / 输出头部）保留的最大字符数。
pub const DETAIL_TEXT_MAX_CHARS: usize = 500;

/// 待记录的事件（调用方只负责如实填写；过滤、截断、打码、落库都在 [`record`]）。
#[derive(Debug, Clone)]
pub struct Event {
    pub category: &'static str,
    /// 发起方，如 `ai:ssh` / `mcp:ssh` / `terminal` / `sql-console` / `system`。
    pub source: String,
    /// 动作：工具名、`exec`、`vault_unlock` 等。
    pub action: String,
    /// 操作对象：会话名、连接名、保险库等；没有明确对象时用 `-`。
    pub target: String,
    /// 一行摘要（列表里直接显示）。
    pub summary: String,
    /// 详情（会整体打码并截断）。
    pub detail: Value,
    /// `ok` | `error` | `rejected`。
    pub result: &'static str,
    pub approval: Option<&'static str>,
    pub duration_ms: Option<u64>,
}

/// 事件时间戳：UTC ISO-8601（毫秒）。固定格式，可直接按字符串比较 / 排序。
pub fn now_ts() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// 按字符数截断，超出部分以 `…` 结尾。
pub fn clip(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// 详情里遇到这些键名（不区分大小写）时，把值整体替换为 `***`。
///
/// 匹配的是**整个键名**：写 `apikey` 和 `api_key` 两个变体，是因为小写化后
/// `apiKey` / `api_key` 分别等于它们。
const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "pwd",
    "secret",
    "clientsecret",
    "token",
    "accesstoken",
    "refreshtoken",
    "sessiontoken",
    "apikey",
    "api_key",
    "authorization",
    "privatekey",
    "private_key",
];

/// 详情打码 + 截断：敏感键的值替换为 `***`，所有字符串按 [`DETAIL_TEXT_MAX_CHARS`] 截断。
pub fn redact(v: &Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, val)| {
                    let sensitive = SENSITIVE_KEYS.contains(&k.to_lowercase().as_str());
                    (k.clone(), if sensitive { Value::String("***".into()) } else { redact(val) })
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        Value::String(s) => Value::String(clip(s, DETAIL_TEXT_MAX_CHARS)),
        other => other.clone(),
    }
}

/// 某个分类当前是否记录（读设置缓存；设置读不出来时按不记录处理）。
pub fn enabled(state: &AppState, category: &str) -> bool {
    crate::config::settings_load_inner(state)
        .map(|s| s.audit.category_enabled(category))
        .unwrap_or(false)
}

/// 记录一条事件。按设置过滤后异步落库，调用方不需要（也拿不到）结果。
///
/// `AppState` 内部全是 `Arc`，克隆只是拷几个指针：放阻塞线程池时带一份克隆
/// 过去即可，不需要 `Arc<AppState>`。
pub fn record(state: &AppState, ev: Event) {
    if !enabled(state, ev.category) {
        return;
    }
    purge_expired_once(state);
    let state = state.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let row = NewAuditEvent {
            category: ev.category.to_string(),
            source: ev.source,
            action: ev.action,
            target: ev.target,
            summary: clip(&ev.summary, SUMMARY_MAX_CHARS),
            detail: Some(redact(&ev.detail).to_string()),
            result: ev.result.to_string(),
            approval: ev.approval.map(str::to_string),
            duration_ms: ev.duration_ms,
        };
        let insert = || -> crate::error::AppResult<i64> {
            let conn = state.conn()?;
            audit_repo::insert(&conn, &row)
        };
        if let Err(e) = insert() {
            log::warn!("[audit] 写入审计记录失败（不影响操作本身）: {e}");
        }
    });
}

/// 安全事件的简写：按 `result` 写 `ok` / `error`，失败原因并入详情的 `error` 字段。
///
/// `detail` 须是 `json!({ … })` 构造的对象（`Null` 也会被 serde_json 提升为对象）。
pub fn security<T>(
    state: &AppState,
    source: &str,
    action: &str,
    target: &str,
    summary: String,
    mut detail: Value,
    result: &crate::error::AppResult<T>,
) {
    let (outcome, error): (&'static str, Option<String>) = match result {
        Ok(_) => ("ok", None),
        Err(e) => ("error", Some(e.to_string())),
    };
    if let Some(err) = error {
        detail["error"] = Value::String(err);
    }
    record(
        state,
        Event {
            category: category::SECURITY,
            source: source.into(),
            action: action.into(),
            target: target.into(),
            summary,
            detail,
            result: outcome,
            approval: None,
            duration_ms: None,
        },
    );
}

// ---------------------------------------------------------------------------
// 连接 id → 显示名
// ---------------------------------------------------------------------------

/// 连接 id → 显示名：`"term:<实例 id>"` / `"db:<连接 id>"` → 会话名 / 连接名。
///
/// 审计记录要写人能读的目标名，但执行路径上手里只有后端实例 id。连接建立时
/// 由命令层登记、断开时注销；进程内存，重启即空（历史记录里已经存了名字）。
static TARGET_LABELS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn label_key(kind: &str, id: &str) -> String {
    format!("{kind}:{id}")
}

/// 登记连接的显示名（id 为空时不登记）。重登记即覆盖。
pub fn set_target_label(kind: &str, id: &str, label: impl Into<String>) {
    if id.is_empty() {
        return;
    }
    if let Ok(mut map) = TARGET_LABELS.lock() {
        map.insert(label_key(kind, id), label.into());
    }
}

/// 注销连接的显示名（断开时调用，避免表随连接累积）。
pub fn clear_target_label(kind: &str, id: &str) {
    if let Ok(mut map) = TARGET_LABELS.lock() {
        map.remove(&label_key(kind, id));
    }
}

/// 查连接的显示名；没登记过（如重启前的连接、或 id 为空）返回 `None`。
pub fn target_label(kind: &str, id: &str) -> Option<String> {
    if id.is_empty() {
        return None;
    }
    TARGET_LABELS
        .lock()
        .ok()?
        .get(&label_key(kind, id))
        .cloned()
}

/// 目标名：有登记用登记名，否则回退到 id；id 也为空时为 `-`。
pub fn target_or(kind: &str, id: &str) -> String {
    target_label(kind, id).unwrap_or_else(|| if id.is_empty() { "-".into() } else { id.to_string() })
}

/// 终端实例的可读目标名。
///
/// 按实例 id 现查，而不是在每条建连路径上登记——建连入口多（连接 / 手动认证 /
/// 复制通道 / 本地终端），现查不会漏。查不到（实例已关闭、或 id 为空）回退到
/// 登记名 / id。
pub fn terminal_target(state: &AppState, instance_id: &str) -> String {
    use crate::state::TerminalSession;
    if instance_id.is_empty() {
        return "-".into();
    }
    // 只取出判断所需的配置 id：不克隆会话，也不把锁带出这个块。
    enum Kind {
        Ssh(String),
        Telnet,
        Local,
    }
    let kind = {
        let terminals = state.terminals.lock();
        terminals.get(instance_id).map(|s| match s {
            TerminalSession::Ssh(ssh) => Kind::Ssh(ssh.session_config_id.clone()),
            TerminalSession::Telnet(_) => Kind::Telnet,
            TerminalSession::Local(_) => Kind::Local,
        })
    };
    match kind {
        Some(Kind::Ssh(config_id)) => {
            let name = state
                .conn()
                .ok()
                .and_then(|conn| {
                    crate::storage::sessions_repo::get_session(&conn, &config_id)
                        .ok()
                        .flatten()
                })
                .map(|s| s.name);
            name.unwrap_or_else(|| target_or("term", instance_id))
        }
        Some(Kind::Telnet) => "Telnet 终端".into(),
        Some(Kind::Local) => "本地终端".into(),
        None => target_or("term", instance_id),
    }
}

// ---------------------------------------------------------------------------
// 关键设置变更
// ---------------------------------------------------------------------------

/// 需要留痕的设置项（JSON 路径 → 界面名称）。
///
/// 这些开关直接决定"AI / MCP 能不能不经确认执行操作"或"记不记审计"，
/// 改动它们本身就是安全事件。
const WATCHED_SETTINGS: &[(&str, &str)] = &[
    ("ai.sshAgent.runMode", "SSH 智能体运行模式"),
    ("ai.sshAgent.commandWhitelist", "SSH 命令白名单"),
    ("ai.sqlAgent.runMode", "SQL 智能体运行模式"),
    ("ai.sqlAgent.sqlMode", "SQL 执行模式"),
    ("ai.fileAccess.enabled", "AI 本地文件读写"),
    // 技能目录决定 AI 免确认就能读取哪些本地文件、遵循哪些指令。
    ("ai.localSkillsDir", "AI 本地技能目录"),
    ("audit.enabled", "审计总开关"),
    ("audit.aiTool", "审计·AI 工具调用"),
    ("audit.mcp", "审计·MCP 调用"),
    ("audit.terminal", "审计·终端命令"),
    ("audit.sql", "审计·SQL 执行"),
    ("audit.security", "审计·安全事件"),
    ("audit.retentionDays", "审计保留天数"),
    ("terminal.outputLog", "终端输出日志落盘"),
];

/// 记录两次设置之间关键项的变化（每变一项一条安全事件；没变则不记）。
///
/// `before` 是写盘前的设置、`after` 是实际落盘的合并结果（多开时可能含另一个
/// 实例的修改——只要这项变了就记，不区分是谁改的）。
pub fn record_settings_changes(state: &AppState, before: &crate::config::Settings, after: &crate::config::Settings) {
    // 开关关闭时不做序列化对比。
    if !enabled(state, category::SECURITY) {
        return;
    }
    let (Ok(before), Ok(after)) = (serde_json::to_value(before), serde_json::to_value(after)) else {
        return;
    };
    for (path, label) in WATCHED_SETTINGS {
        let (old, new) = (json_path(&before, path), json_path(&after, path));
        if old == new {
            continue;
        }
        record(
            state,
            Event {
                category: category::SECURITY,
                source: "settings".into(),
                action: "settings_change".into(),
                target: (*label).into(),
                summary: format!("{label}：{} → {}", json_display(&old), json_display(&new)),
                detail: serde_json::json!({ "path": path, "old": old, "new": new }),
                result: "ok",
                approval: None,
                duration_ms: None,
            },
        );
    }
}

/// 按 `a.b.c` 路径取 JSON 值；路径不存在返回 `Null`。
fn json_path<'a>(v: &'a Value, path: &str) -> &'a Value {
    path.split('.').fold(v, |cur, key| &cur[key])
}

/// 设置值的展示：字符串去掉引号，布尔 / 数字原样，`null` 显示为「未设置」。
fn json_display(v: &Value) -> String {
    match v {
        Value::Null => "未设置".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// 保留期清理
// ---------------------------------------------------------------------------

/// 本进程是否已做过保留期清理（每次启动做一次即可，放在首次写审计时触发）。
static PURGE_DONE: AtomicBool = AtomicBool::new(false);

/// 首次调用时删除超过保留期的记录（`retentionDays = 0` 表示永不清理）。
fn purge_expired_once(state: &AppState) {
    if PURGE_DONE.swap(true, Ordering::Relaxed) {
        return;
    }
    let days = match crate::config::settings_load_inner(state) {
        Ok(s) => s.audit.retention_days,
        Err(_) => return,
    };
    if days == 0 {
        return;
    }
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(days as i64))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let state = state.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let purge = || -> crate::error::AppResult<usize> {
            let conn = state.conn()?;
            audit_repo::delete_before(&conn, Some(&cutoff))
        };
        match purge() {
            Ok(0) => {}
            Ok(n) => log::info!("[audit] 已清理 {n} 条超过保留期（{days} 天）的审计记录"),
            Err(e) => log::warn!("[audit] 清理过期审计记录失败: {e}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clip_counts_chars_not_bytes_and_marks_truncation() {
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("abcdef", 3), "abc…");
        // 中文一个字算一个字符
        assert_eq!(clip("磁盘清理流程", 4), "磁盘清理…");
    }

    #[test]
    fn redact_masks_sensitive_keys_at_any_depth_and_case() {
        let v = json!({
            "password": "p@ss",
            "API_KEY": "sk-1",
            "nested": { "Token": "t", "keep": "v" },
            "list": [{ "secret": "s" }, "plain"],
            "sql": "SELECT 1"
        });
        let out = redact(&v);
        assert_eq!(out["password"], "***");
        assert_eq!(out["API_KEY"], "***");
        assert_eq!(out["nested"]["Token"], "***");
        assert_eq!(out["nested"]["keep"], "v");
        assert_eq!(out["list"][0]["secret"], "***");
        assert_eq!(out["list"][1], "plain");
        assert_eq!(out["sql"], "SELECT 1");
    }

    #[test]
    fn redact_clips_long_strings() {
        let long = "x".repeat(DETAIL_TEXT_MAX_CHARS + 10);
        let out = redact(&json!({ "command": long }));
        let s = out["command"].as_str().unwrap();
        assert_eq!(s.chars().count(), DETAIL_TEXT_MAX_CHARS + 1);
        assert!(s.ends_with('…'));
    }

    #[test]
    fn now_ts_is_fixed_width_utc() {
        let ts = now_ts();
        assert!(ts.ends_with('Z'), "{ts}");
        assert_eq!(ts.len(), 24, "{ts}");
        assert!(ts.starts_with("20"), "{ts}");
    }

    /// 目标名登记表：覆盖、注销、回退。
    #[test]
    fn target_labels_override_clear_and_fall_back() {
        set_target_label("test-kind", "id-1", "old");
        set_target_label("test-kind", "id-1", "new");
        assert_eq!(target_label("test-kind", "id-1").as_deref(), Some("new"));
        clear_target_label("test-kind", "id-1");
        assert_eq!(target_label("test-kind", "id-1"), None);
        assert_eq!(target_or("test-kind", "id-1"), "id-1");
        assert_eq!(target_or("test-kind", ""), "-");
        // 空 id 不登记
        set_target_label("test-kind", "", "x");
        assert_eq!(target_label("test-kind", ""), None);
    }
}
