//! 命令历史命令（终端智能补全的数据源）。
//!
//! 历史在终端输入回车时记录（前端从屏幕缓冲提取命令文本），存入 SQLite
//! `history` 表（见 [`crate::storage::history_repo`]）。补全建议读取全局
//! 最近历史（跨会话、按命令去重），与 shell 的 Ctrl+R 体验一致。
//!
//! 全部 async + spawn_blocking：`history_add` 在**每次回车**时触发，同步命令
//! 在主线程执行 SQLite 事务（含按 command 去重的 DELETE 全表扫描）会周期性
//! 卡 UI；随历史积累变慢后愈发明显。

use tauri::{Manager, State};

use crate::error::{AppError, AppResult};
use crate::state::AppState;
use crate::storage::history_repo::{self, HistoryEntry};

/// 单条命令的最大记录长度（超长命令不记录——多为粘贴的脚本/密钥，
/// 对补全无价值且有隐私风险）。前端已有同款过滤，这里双保险。
const MAX_COMMAND_LEN: usize = 512;

/// 新增一条命令历史（同命令只保留最新一次执行，自动去重）。
#[tauri::command]
pub async fn history_add(
    session_id: String,
    command: String,
    state: State<'_, AppState>,
) -> AppResult<i64> {
    let cmd = command.trim().to_string();
    if cmd.is_empty() {
        return Err(AppError::InvalidInput("命令不能为空".into()));
    }
    // 超长命令不进补全历史，但仍要进审计（见 audit_terminal_command）。
    let too_long = cmd.chars().count() > MAX_COMMAND_LEN;
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        audit_terminal_command(&state, &conn, &session_id, &cmd);
        if too_long {
            return Ok(0);
        }
        let entry = HistoryEntry {
            id: None,
            session_id,
            command: cmd,
            exit_code: None,
            run_at: chrono::Local::now().to_rfc3339(),
        };
        history_repo::add_history_dedup(&conn, &entry)
    })
    .await
    .map_err(|e| AppError::Storage(format!("历史写入任务失败: {}", e)))?
}

/// 审计：终端里执行的每条命令都留一条记录。
///
/// 与补全历史不同——历史表按命令去重（同一命令只留最新一次）且不记超长命令，
/// 不能当审计用；这里逐条留痕，超长命令也记（只留存开头部分）。
///
/// `session_id` 是会话配置 id；本地终端没有配置，前端传的是终端实例 id——
/// 查不到配置时按终端实例解析目标名（本地终端 / Telnet / 已删除配置的会话）。
fn audit_terminal_command(state: &AppState, conn: &crate::storage::db::DbConn, session_id: &str, cmd: &str) {
    use crate::audit::{self, category, Event};
    // 先查开关：关闭时省掉会话查询。
    if !audit::enabled(state, category::TERMINAL) {
        return;
    }
    let target = match crate::storage::sessions_repo::get_session(conn, session_id) {
        Ok(Some(s)) => s.name,
        Ok(None) => audit::terminal_target(state, session_id),
        // 查询出错（极少见）：不猜，直接用 id，宁可目标名难看也不丢这条记录。
        Err(_) => session_id.to_string(),
    };
    audit::record(
        state,
        Event {
            category: category::TERMINAL,
            source: "terminal".into(),
            action: "exec".into(),
            target,
            summary: cmd.to_string(),
            detail: serde_json::json!({ "command": cmd, "sessionId": session_id }),
            result: "ok",
            approval: None,
            duration_ms: None,
        },
    );
}

/// 全局最近历史（按命令去重，新→旧），用于终端补全建议。
#[tauri::command]
pub async fn history_recent(limit: u32, state: State<'_, AppState>) -> AppResult<Vec<HistoryEntry>> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        history_repo::list_recent_history(&conn, limit.clamp(1, 1000))
    })
    .await
    .map_err(|e| AppError::Storage(format!("历史读取任务失败: {}", e)))?
}

/// 删除一条历史（补全弹窗的删除按钮）。
#[tauri::command]
pub async fn history_delete(id: i64, state: State<'_, AppState>) -> AppResult<()> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        history_repo::delete_history(&conn, id)
    })
    .await
    .map_err(|e| AppError::Storage(format!("历史删除任务失败: {}", e)))?
}

/// 关键字模糊搜索历史（所有会话范围）。
#[tauri::command]
pub async fn history_search(
    keyword: String,
    limit: u32,
    state: State<'_, AppState>,
) -> AppResult<Vec<HistoryEntry>> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        history_repo::search_history(&conn, &keyword, limit.clamp(1, 1000))
    })
    .await
    .map_err(|e| AppError::Storage(format!("历史搜索任务失败: {}", e)))?
}
