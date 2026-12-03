//! DB（MySQL / PostgreSQL）相关的 Tauri 命令。
//!
//! 命令一览：
//! - [`db_list_profiles`] / [`db_save_profile`] / [`db_delete_profile`]：profile CRUD。
//! - [`db_connect`]：按 profile 建立连接（按 kind 分发方言，直连或 SSH 隧道），
//!   返回 connId。
//! - [`db_disconnect`]：断开连接。
//! - [`db_exec_sql`]：执行 SQL，结果通过 `db:query_result` 事件推送。
//! - [`db_list_tables`] / [`db_list_databases`] / [`db_describe_table`] /
//!   [`db_show_create_table`]：元数据（按方言生成 SQL，见
//!   [`crate::database::DbConnHandle`]）。
//! - [`db_export_sql_file`]：把表 / 查询结果导出为本地 SQL 文件。
//! - [`db_check_sql_file`] / [`db_source_sql_file`] / [`db_cancel_sql_file`]：预检、
//!   执行（source）、停止执行本地 SQL 文件；进度经 `db:file_progress` 事件推送。
//!   引擎见 [`crate::database::sqlfile`]（与 DB MCP 的 export_sql / source_sql 共用）。
//!
//! 所有在本模块内访问 SQLite 的命令一律 async + `spawn_blocking`：Tauri 的非
//! async 命令在**主线程**执行，取连接（池耗尽等待上限 5s）或 SQLite 写锁等待
//! （`busy_timeout` 5000ms）会直接冻结整个窗口。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State};
use tokio_util::sync::CancellationToken;

use crate::database::profiles::{list_db_profiles, upsert_db_profile, DbGroup, DbProfile};
use crate::database::script_split::ScriptStatement;
use crate::database::{sqlfile, DbConnHandle};
use crate::error::{AppError, AppResult};
use crate::events::{
    emit, DbFileProgressEvent, DbQueryResultEvent, DB_FILE_PROGRESS, DB_QUERY_RESULT,
};
use crate::state::AppState;
use crate::storage::sessions_repo::get_session;

// ===========================================================================
// profile CRUD
// ===========================================================================

#[tauri::command]
pub async fn db_list_profiles(state: State<'_, AppState>) -> AppResult<Vec<DbProfile>> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        list_db_profiles(&conn)
    })
    .await
    .map_err(|e| AppError::Storage(format!("读取数据库连接列表任务失败: {}", e)))?
}

#[tauri::command]
pub async fn db_save_profile(profile: DbProfile, state: State<'_, AppState>) -> AppResult<()> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        upsert_db_profile(&conn, &profile)
    })
    .await
    .map_err(|e| AppError::Storage(format!("保存数据库连接任务失败: {}", e)))?
}

#[tauri::command]
pub async fn db_delete_profile(id: String, state: State<'_, AppState>) -> AppResult<()> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        crate::database::profiles::delete_db_profile(&conn, &id)
    })
    .await
    .map_err(|e| AppError::Storage(format!("删除数据库连接任务失败: {}", e)))?
}

// ===========================================================================
// DB 分组 CRUD
// ===========================================================================

#[tauri::command]
pub async fn db_list_groups(state: State<'_, AppState>) -> AppResult<Vec<DbGroup>> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        crate::database::profiles::list_db_groups(&conn)
    })
    .await
    .map_err(|e| AppError::Storage(format!("读取数据库分组任务失败: {}", e)))?
}

#[tauri::command]
pub async fn db_save_group(group: DbGroup, state: State<'_, AppState>) -> AppResult<()> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        crate::database::profiles::upsert_db_group(&conn, &group)
    })
    .await
    .map_err(|e| AppError::Storage(format!("保存数据库分组任务失败: {}", e)))?
}

#[tauri::command]
pub async fn db_delete_group(id: String, state: State<'_, AppState>) -> AppResult<()> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        crate::database::profiles::delete_db_group(&conn, &id)
    })
    .await
    .map_err(|e| AppError::Storage(format!("删除数据库分组任务失败: {}", e)))?
}

// ===========================================================================
// 连接管理
// ===========================================================================

/// 建立数据库连接，返回 connId。
///
/// 按 profile.kind 分发到 MySQL / PostgreSQL 实现；根据 profile 是否设置了
/// `ssh_session_config_id` 选择直连或 SSH 隧道。建好的 [`DbConnHandle`]
/// 存入 `state.db_conns`。
///
/// 同步的 SQLite 查询与 vault 解析放进 `spawn_blocking`：async 命令直接在
/// tokio worker 线程上执行同步 IO，会话并发时会造成运行时抖动。
#[tauri::command]
pub async fn db_connect(profile_id: String, state: State<'_, AppState>) -> AppResult<String> {
    // SQLite（本地文件）无需凭据，走独立分支：profile.host 即文件路径。
    {
        let sqlite_path = {
            let conn = state.conn()?;
            crate::database::profiles::get_db_profile(&conn, &profile_id)?
                .filter(|p| crate::database::normalize_kind(&p.kind) == "sqlite")
                .map(|p| p.host.clone())
        };
        if let Some(path) = sqlite_path {
            if path.trim().is_empty() {
                return Err(AppError::InvalidInput(
                    "SQLite profile 的 host 字段需填数据库文件路径".into(),
                ));
            }
            let conn_obj = DbConnHandle::Sqlite(std::sync::Arc::new(
                crate::database::sqlite::SqliteConn::open(&path)?,
            ));
            let conn_id = uuid::Uuid::new_v4().to_string();
            state.db_conns.lock().insert(conn_id.clone(), conn_obj);
            log::info!("[db_connect] SQLite 已连接: {path}");
            audit_db_connected(&state, &conn_id, &format!("SQLite {path}"), "sqlite");
            return Ok(conn_id);
        }
    }

    // 1+2. 取 profile、解析数据库密码（同步 IO → 阻塞线程池）。
    let st = state.inner().clone();
    let (profile, db_pass) = tokio::task::spawn_blocking(move || -> AppResult<_> {
        let profile = {
            let conn = st.conn()?;
            crate::database::profiles::get_db_profile(&conn, &profile_id)?
                .ok_or_else(|| AppError::NotFound(format!("DB profile {profile_id} 不存在")))?
        };
        let db_pass = {
            let cred_id = profile
                .credential_id
                .as_ref()
                .ok_or_else(|| AppError::Auth("DB profile 缺少 credential_id".to_string()))?;
            let vault_guard = st.vault_read()?;
            let vault = vault_guard
                .as_ref()
                .ok_or_else(|| AppError::Auth("保险库未解锁".to_string()))?
                .clone();
            drop(vault_guard);
            let conn = st.conn()?;
            crate::database::fetch_db_password(&conn, cred_id, &vault)?
        };
        Ok((profile, db_pass))
    })
    .await
    .map_err(|e| AppError::Storage(format!("后台任务失败: {}", e)))??;

    // 3. 建立连接（SSH 隧道参数在两种方言下共用，仅建连函数不同）。
    let conn_obj: DbConnHandle = match crate::database::normalize_kind(&profile.kind) {
        "postgres" => {
            let pg = if let Some(ssh_id) = &profile.ssh_session_config_id {
                let (ssh_config, resolved) = resolve_ssh(&state, ssh_id)?;
                crate::database::postgres::connect_via_ssh(
                    &ssh_config,
                    resolved,
                    &profile.host,
                    profile.port,
                    &profile.username,
                    &db_pass,
                    profile.default_database.as_deref(),
                    state.inner().clone(),
                )
                .await?
            } else {
                crate::database::postgres::connect_direct(
                    &profile.host,
                    profile.port,
                    &profile.username,
                    &db_pass,
                    profile.default_database.as_deref(),
                )
                .await?
            };
            DbConnHandle::Postgres(std::sync::Arc::new(pg))
        }
        _ => {
            let my = if let Some(ssh_id) = &profile.ssh_session_config_id {
                let (ssh_config, resolved) = resolve_ssh(&state, ssh_id)?;
                crate::database::mysql::connect_via_ssh(
                    &ssh_config,
                    resolved,
                    &profile.host,
                    profile.port,
                    &profile.username,
                    &db_pass,
                    profile.default_database.as_deref(),
                    state.inner().clone(),
                )
                .await?
            } else {
                crate::database::mysql::connect_direct(
                    &profile.host,
                    profile.port,
                    &profile.username,
                    &db_pass,
                    profile.default_database.as_deref(),
                )
                .await?
            };
            DbConnHandle::MySql(std::sync::Arc::new(my))
        }
    };

    // 4. 登记。
    let conn_id = uuid::Uuid::new_v4().to_string();
    state.db_conns.lock().insert(conn_id.clone(), conn_obj);
    audit_db_connected(
        &state,
        &conn_id,
        &profile.name,
        crate::database::normalize_kind(&profile.kind),
    );

    Ok(conn_id)
}

/// 审计：数据库连接建立。同时登记连接的显示名——之后的 SQL 审计靠它把连接 id
/// 换成可读的目标名（见 [`crate::audit::set_target_label`]）。
fn audit_db_connected(state: &AppState, conn_id: &str, name: &str, kind: &str) {
    use crate::audit::{self, category, Event};
    audit::set_target_label("db", conn_id, name);
    audit::record(
        state,
        Event {
            category: category::SECURITY,
            source: "sql-console".into(),
            action: "db_connect".into(),
            target: name.to_string(),
            summary: format!("连接数据库 {name}（{kind}）"),
            detail: serde_json::json!({ "connId": conn_id, "kind": kind }),
            result: "ok",
            approval: None,
            duration_ms: None,
        },
    );
}

/// 审计：SQL 控制台里的一条语句（只留存开头部分，见 [`crate::audit`]）。
///
/// `approval` / `result` 区分三种情形：正常执行（ok / error）、被只读模式拦截
/// （blocked / rejected）、切换当前库（use_database）。
#[allow(clippy::too_many_arguments)]
fn audit_sql(
    state: &AppState,
    conn_id: &str,
    sql: &str,
    action: &str,
    result: &'static str,
    approval: Option<&'static str>,
    error: Option<String>,
    elapsed_ms: u64,
    rows: usize,
    affected: u64,
) {
    use crate::audit::{self, category, Event};
    audit::record(
        state,
        Event {
            category: category::SQL,
            source: "sql-console".into(),
            action: action.into(),
            target: audit::target_or("db", conn_id),
            summary: sql.to_string(),
            detail: serde_json::json!({
                "sql": sql,
                "error": error,
                "elapsedMs": elapsed_ms,
                "rows": rows,
                "affected": affected,
            }),
            result,
            approval,
            duration_ms: if elapsed_ms > 0 { Some(elapsed_ms) } else { None },
        },
    );
}

/// 解析 SSH 隧道所需的会话配置与凭据（MySQL / PG 共用）。
fn resolve_ssh(
    state: &State<'_, AppState>,
    ssh_id: &str,
) -> AppResult<(crate::storage::sessions_repo::Session, crate::ssh::session::ResolvedCredential)> {
    let ssh_config = {
        let conn = state.conn()?;
        get_session(&conn, ssh_id)?
            .ok_or_else(|| AppError::NotFound(format!("SSH 会话 {ssh_id} 不存在")))?
    };
    let resolved = {
        let vault_guard = state.vault_read()?;
        let vault = vault_guard
            .as_ref()
            .ok_or_else(|| AppError::Auth("保险库未解锁".to_string()))?
            .clone();
        drop(vault_guard);
        let conn = state.conn()?;
        crate::ssh::session::resolve_credential(&ssh_config, &vault, &conn)?
    };
    Ok((ssh_config, resolved))
}

/// 断开连接。
#[tauri::command]
pub async fn db_disconnect(conn_id: String, state: State<'_, AppState>) -> AppResult<()> {
    let conn_obj = state
        .db_conns
        .lock()
        .remove(&conn_id)
        .ok_or_else(|| AppError::NotFound(format!("DB 连接 {conn_id} 不存在")))?;
    conn_obj.close().await;
    // 审计：断开连接（目标名在注销登记之前取）。
    {
        use crate::audit::{self, category, Event};
        let target = audit::target_or("db", &conn_id);
        audit::clear_target_label("db", &conn_id);
        audit::record(
            &state,
            Event {
                category: category::SECURITY,
                source: "sql-console".into(),
                action: "db_disconnect".into(),
                target: target.clone(),
                summary: format!("断开数据库连接 {target}"),
                detail: serde_json::json!({ "connId": conn_id }),
                result: "ok",
                approval: None,
                duration_ms: None,
            },
        );
    }
    Ok(())
}

/// 切换连接的当前库（schema）。前端点库节点 / 新建库标签时调用。
///
/// MySQL：记录 current_db，之后该连接上的所有查询都自动带
/// `USE \`db\``（见 [`crate::database::mysql::MySqlConn::execute`]）。
/// PostgreSQL：换库重连（pool 替换，见 [`crate::database::postgres::PgConn::use_database`]）。
/// 传 `None` 清除（回落到 profile 的默认库）。
#[tauri::command]
pub async fn db_use_database(
    conn_id: String,
    database: Option<String>,
    state: State<'_, AppState>,
) -> AppResult<()> {
    let conn_obj = state
        .db_conns
        .lock()
        .get(&conn_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("DB 连接 {conn_id} 不存在")))?;
    // 审计：切换当前库（之后这条连接上的语句都落在新库上）。
    let result = conn_obj.use_database(database.as_deref()).await;
    let use_sql = match database.as_deref() {
        Some(db) => format!("USE `{db}`"),
        None => "USE（恢复默认库）".to_string(),
    };
    audit_sql(
        &state,
        &conn_id,
        &use_sql,
        "use_database",
        if result.is_ok() { "ok" } else { "error" },
        None,
        result.as_ref().err().map(|e| e.to_string()),
        0,
        0,
        0,
    );
    result?;
    Ok(())
}

// ===========================================================================
// SQL 执行
// ===========================================================================

/// 只读模式强制校验（后端兜底；前端判定可被 `WITH`/`SELECT INTO OUTFILE` 等
/// 形式绕过，必须由后端按实际收到的 SQL 复核）。
///
/// 逐条检查输入里的每条非空语句：必须通过 [`crate::ai::tools::is_readonly_sql`]
/// （SELECT/SHOW/EXPLAIN/DESCRIBE/DESC/TABLE/VALUES，WITH 引导的 CTE 由
/// sql_first_keyword 解析成主语句关键字后再判定），且不携带"查询形态的写
/// 副作用"（`SELECT ... INTO OUTFILE/DUMPFILE`、`LOAD_FILE` 等，见
/// [`crate::ai::tools::readonly_side_effect`]）。主语句是 SELECT 但 CTE 体内
/// 带 INSERT/UPDATE/DELETE/MERGE 的"数据修改 CTE"由
/// [`crate::ai::tools::strict_readonly_side_effect`] 拦截。违反任一即返回错误。
///
/// 副作用检测与控制台 / AI / MCP 共用同一实现（`is_readonly_sql` 内部已含），
/// 避免"一处修了别处漏了"。单条语句的判定在 [`sqlfile::readonly_violation`]。
fn enforce_read_only(sql: &str, kind: &str) -> AppResult<()> {
    // 引号与注释感知切分（方言由 kind 决定）：字符串字面量/注释内的分号不是
    // 语句边界——裸 split(';') 会把 `WHERE c='a;b'` 的残段或注释里的后文切
    // 出来，首关键字判定必失败、误拒合法查询（如 `SELECT 1 -- note; later`）。
    for stmt in crate::database::script_split::top_level_fragments(sql, kind) {
        let s = stmt.trim();
        if s.is_empty() {
            continue;
        }
        if let Some(reason) = sqlfile::readonly_violation(s) {
            return Err(AppError::Auth(reason));
        }
    }
    Ok(())
}

/// 执行前判定结果（`db_classify_sql` 返回，前端据此决定拦 / 确认 / 执行）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlGuard {
    /// 实际将被执行的语句（输入里最后一条非空语句；引号/注释感知切分）。
    pub statement: String,
    /// 多语句里最后一个 `USE` 的库名（前端据此切库）。
    pub use_database: Option<String>,
    /// 只读模式的拒绝原因；`None` = 放行。
    pub readonly_blocked: Option<String>,
    /// 危险二次确认的原因；`None` = 无需确认。
    pub danger: Option<String>,
}

/// SQL 控制台的执行前判定（**引号/注释感知**）。
///
/// 历史缺陷（2026-11-25 审查 A7）：前端用关键字启发式判定——`DELETE FROM t -- 清理`
/// 因行尾注释不触发危险确认；`DELETE/**/FROM` 的首 token 既不在只读集合也不在
/// 危险集合；`SELECT ';' AS a` 被裸 split(';') 切成残段。这里把判定下沉到后端，
/// 与 AI/MCP 共用同一套实现：
/// - 语句切分：`script_split::top_level_fragments`（引号/注释/方言感知）；
/// - 只读闸门：`is_readonly_sql`（含数据修改 CTE、`SELECT … INTO`、副作用函数）；
/// - 危险判定：`sql_confirm_reason`。
///
/// 执行语义与前端既有行为一致：只执行**最后一条**非空语句；`USE` 单独提取
/// （多语句里最后一个生效），因为后端执行 `USE` 只更新连接的 current_db。
#[tauri::command]
pub async fn db_classify_sql(
    conn_id: String,
    sql: String,
    state: State<'_, AppState>,
) -> AppResult<SqlGuard> {
    // 方言决定切分规则（字符串/注释边界、PG 的 $$、SQL Server 的 GO）。
    let kind = {
        let conns = state.db_conns.lock();
        conns
            .get(&conn_id)
            .map(|c| c.kind())
            .ok_or_else(|| AppError::NotFound(format!("DB 连接 {conn_id} 不存在")))?
    };
    let fragments = crate::database::script_split::top_level_fragments(&sql, kind);

    // 最后一条非空语句 = 实际执行目标（与"只执行最后一条"的语义一致）。
    let statement = fragments
        .iter()
        .rev()
        .find(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    // 多语句里的 USE（最后一个生效）。
    let mut use_database: Option<String> = None;
    for stmt in &fragments {
        if let Some(Some(db)) = crate::database::mysql::parse_use_statement(stmt) {
            use_database = Some(db);
        }
    }

    if statement.is_empty() {
        return Ok(SqlGuard {
            statement,
            use_database,
            readonly_blocked: Some("没有可执行的语句".to_string()),
            danger: None,
        });
    }

    // 纯 USE 语句在只读模式下放行（后端 db_exec_sql 也先拦 USE、不走只读闸门）。
    let is_pure_use = crate::database::mysql::parse_use_statement(&statement).is_some();
    let readonly_blocked = if is_pure_use || crate::ai::tools::is_readonly_sql(&statement) {
        None
    } else {
        Some(
            crate::ai::tools::readonly_side_effect(&statement)
                .or_else(|| crate::ai::tools::strict_readonly_side_effect(&statement))
                .unwrap_or_else(|| {
                    "只读模式只允许 SELECT / SHOW / EXPLAIN / DESCRIBE / DESC / TABLE / VALUES"
                        .to_string()
                }),
        )
    };

    Ok(SqlGuard {
        danger: crate::ai::tools::sql_confirm_reason(&statement),
        statement,
        use_database,
        readonly_blocked,
    })
}

/// 执行一条 SQL，结果通过 `db:query_result` 事件推送（前端用 queryId 匹配）。
///
/// 注意：本命令始终返回 `Ok(())`，查询错误也通过事件的 `error` 字段返回，
/// 以便前端通过同一回调拿到成功/失败。
#[tauri::command]
pub async fn db_exec_sql(
    conn_id: String,
    sql: String,
    query_id: String,
    read_only: bool,
    state: State<'_, AppState>,
    app: AppHandle,
) -> AppResult<()> {
    // SQL 全文可能含敏感数据（INSERT/UPDATE 的明文值），日志只记前 200 字符。
    let sql_log: String = sql.chars().take(200).collect();
    log::info!(
        "[db_exec_sql] 收到请求: conn_id={}, query_id={}, sql={}{}",
        conn_id,
        query_id,
        sql_log,
        if sql.chars().count() > 200 { "…" } else { "" }
    );

    // 取出 conn 句柄（enum 克隆，不持有锁跨 await）；db_conns 的值可克隆，
    // 多个命令可并发操作同一连接，不会互相 remove/insert 竞争。
    let conn_obj = state
        .db_conns
        .lock()
        .get(&conn_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("DB 连接 {conn_id} 不存在")))?;

    // USE 语句拦截：pool 语义下直接执行 USE 只对单条连接生效（MySQL），
    // PG 则没有 USE 语句——统一由本层处理：MySQL 记录当前库、PG 换库重连
    // （见 DbConnHandle::use_database），语句本身不再发给数据库。
    if let Some(use_db) = crate::database::mysql::parse_use_statement(&sql) {
        // 裸 `USE`（无库名）是语法错误：parse_use_statement 以 Some(None) 标记、
        // 约定由本层报错——不能与 use_database 的合法 None（显式清库，仅
        // db_use_database 命令使用）混同，否则用户得到"切换成功"，当前库
        // 还被静默重置回连接默认库。
        let Some(use_db) = use_db else {
            let event = DbQueryResultEvent {
                query_id,
                columns: Vec::new(),
                rows: Vec::new(),
                affected: 0,
                truncated: false,
                error: Some("USE 语句缺少库名".to_string()),
                elapsed_ms: 0,
            };
            emit(&app, DB_QUERY_RESULT, event);
            return Ok(());
        };
        let set_res = conn_obj.use_database(Some(use_db.as_str())).await;
        audit_sql(
            &state,
            &conn_id,
            &sql,
            "use_database",
            if set_res.is_ok() { "ok" } else { "error" },
            None,
            set_res.as_ref().err().map(|e| e.to_string()),
            0,
            0,
            0,
        );
        let event = match set_res {
            Ok(()) => {
                log::info!("[db_exec_sql] USE 切换当前库: {}", use_db);
                DbQueryResultEvent {
                    query_id,
                    columns: Vec::new(),
                    rows: Vec::new(),
                    affected: 0,
                    truncated: false,
                    error: None,
                    elapsed_ms: 0,
                }
            }
            Err(e) => DbQueryResultEvent {
                query_id,
                columns: Vec::new(),
                rows: Vec::new(),
                affected: 0,
                truncated: false,
                error: Some(e.to_string()),
                elapsed_ms: 0,
            },
        };
        emit(&app, DB_QUERY_RESULT, event);
        return Ok(());
    }

    // 只读模式强制校验：USE 已放行（纯切库无副作用），其余语句逐条复核。
    if read_only {
        if let Err(e) = enforce_read_only(&sql, conn_obj.kind()) {
            log::info!("[db_exec_sql] 只读模式拦截: query_id={}, {}", query_id, e);
            audit_sql(
                &state,
                &conn_id,
                &sql,
                "exec_sql",
                "rejected",
                Some(crate::audit::approval::BLOCKED),
                Some(e.to_string()),
                0,
                0,
                0,
            );
            let event = DbQueryResultEvent {
                query_id,
                columns: Vec::new(),
                rows: Vec::new(),
                affected: 0,
                truncated: false,
                error: Some(e.to_string()),
                elapsed_ms: 0,
            };
            emit(&app, DB_QUERY_RESULT, event);
            return Ok(());
        }
    }

    log::info!("[db_exec_sql] 取出 conn 成功，开始执行");

    let start = Instant::now();
    // MySQL 自动带当前库执行（每条查询前 USE）；PG 的库在连接层已确定。
    let res = conn_obj.execute(&sql, 1000).await;
    let elapsed_ms = start.elapsed().as_millis() as u64;
    log::info!(
        "[db_exec_sql] 执行完成, 耗时 {}ms, 结果: {}",
        elapsed_ms,
        if res.is_ok() { "ok" } else { "err" }
    );
    // 审计：SQL 控制台里执行的每一条语句（先于下面的 match 取结果，match 会消费 res）。
    {
        let (rows, affected) = res
            .as_ref()
            .map(|qr| (qr.rows.len(), qr.affected))
            .unwrap_or((0, 0));
        audit_sql(
            &state,
            &conn_id,
            &sql,
            "exec_sql",
            if res.is_ok() { "ok" } else { "error" },
            None,
            res.as_ref().err().map(|e| e.to_string()),
            elapsed_ms,
            rows,
            affected,
        );
    }

    let event = match res {
        Ok(qr) => DbQueryResultEvent {
            query_id,
            columns: qr.columns,
            rows: qr.rows,
            affected: qr.affected,
            truncated: qr.truncated,
            error: None,
            elapsed_ms,
        },
        Err(e) => DbQueryResultEvent {
            query_id,
            columns: Vec::new(),
            rows: Vec::new(),
            affected: 0,
            truncated: false,
            error: Some(e.to_string()),
            elapsed_ms,
        },
    };
    emit(&app, DB_QUERY_RESULT, event);
    log::info!("[db_exec_sql] 已 emit db:query_result, conn_id={}", conn_id);
    Ok(())
}

// ===========================================================================
// 辅助查询
// ===========================================================================

/// 列出表（可选指定库；方言差异由 [`DbConnHandle::list_tables`] 处理）。
#[tauri::command]
pub async fn db_list_tables(
    conn_id: String,
    database: Option<String>,
    state: State<'_, AppState>,
) -> AppResult<Vec<String>> {
    let conn_obj = state
        .db_conns
        .lock()
        .get(&conn_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("DB 连接 {conn_id} 不存在")))?;
    conn_obj.list_tables(database.as_deref()).await
}

/// 列出服务器上所有可访问的数据库。
#[tauri::command]
pub async fn db_list_databases(
    conn_id: String,
    state: State<'_, AppState>,
) -> AppResult<Vec<String>> {
    let conn_obj = state
        .db_conns
        .lock()
        .get(&conn_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("DB 连接 {conn_id} 不存在")))?;
    conn_obj.list_databases().await
}

/// 表结构（方言差异由 [`DbConnHandle::describe_table`] 处理）。
///
/// `table` 支持 `db.table`（PG 为 `schema.table`）限定名或仅 `table`。
#[tauri::command]
pub async fn db_describe_table(
    conn_id: String,
    table: String,
    state: State<'_, AppState>,
) -> AppResult<crate::database::QueryResult> {
    let conn_obj = state
        .db_conns
        .lock()
        .get(&conn_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("DB 连接 {conn_id} 不存在")))?;
    conn_obj.describe_table(&table).await
}

/// 获取建表 DDL（用于 AI 拖表附加表结构上下文）。
///
/// MySQL 为 `SHOW CREATE TABLE` 原文；PG 由 pg_catalog 生成近似 DDL
/// （见 [`DbConnHandle::table_ddl`]）。
#[tauri::command]
pub async fn db_show_create_table(
    conn_id: String,
    database: Option<String>,
    table: String,
    state: State<'_, AppState>,
) -> AppResult<String> {
    let conn_obj = state
        .db_conns
        .lock()
        .get(&conn_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("DB 连接 {conn_id} 不存在")))?;
    conn_obj.table_ddl(database.as_deref(), &table).await
}

// ===========================================================================
// 多厂商扩展（P1）：能力开关 / 浏览模式分页 SQL / 脚本执行
// ===========================================================================

/// 连接的方言能力（前端 UI 显隐的单一事实来源）。
#[tauri::command]
pub fn db_capabilities(
    conn_id: String,
    state: State<'_, AppState>,
) -> AppResult<crate::database::DbCapabilities> {
    let caps = {
        let conns = state.db_conns.lock();
        let conn_obj = conns
            .get(&conn_id)
            .ok_or_else(|| AppError::NotFound(format!("DB 连接 {conn_id} 不存在")))?;
        conn_obj.capabilities().clone()
    };
    Ok(caps)
}

/// 生成"浏览模式"的分页 SELECT（只生成文本，前端放进编辑器执行）。
///
/// 点表浏览数据 / 翻页时调用：方言分页差异（LIMIT/OFFSET vs FETCH vs TOP）
/// 收敛在后端，前端 UI 完全不感知方言。
#[tauri::command]
pub fn db_default_table_query(
    conn_id: String,
    table: String,
    limit: u32,
    offset: u32,
    state: State<'_, AppState>,
) -> AppResult<String> {
    let sql = {
        let conns = state.db_conns.lock();
        let conn_obj = conns
            .get(&conn_id)
            .ok_or_else(|| AppError::NotFound(format!("DB 连接 {conn_id} 不存在")))?;
        conn_obj.default_table_query(&table, limit, offset)?
    };
    Ok(sql)
}

/// 一条脚本语句的执行结果（脚本模式）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptStmtResult {
    pub line: u32,
    /// 语句前 200 字符（失败定位展示）。
    pub sql_preview: String,
    pub affected: u64,
    /// 出错时的错误信息；None = 成功。
    pub error: Option<String>,
}

/// 按方言切分 SQL 脚本并逐条执行（首错即停）。
///
/// 切分器见 [`crate::database::script_split`]（字符串/注释/MySQL DELIMITER/
/// PG dollar-quoting/SQL Server GO）。同步返回每条结果；失败条目带行号。
#[tauri::command]
pub async fn db_execute_script(
    conn_id: String,
    script: String,
    read_only: bool,
    state: State<'_, AppState>,
) -> AppResult<Vec<ScriptStmtResult>> {
    let conn_obj = state
        .db_conns
        .lock()
        .get(&conn_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("DB 连接 {conn_id} 不存在")))?;

    let kind = conn_obj.kind();
    let stmts = crate::database::script_split::split_sql_script(&script, kind);
    let mut out = Vec::with_capacity(stmts.len());
    // 审计用：记下是被只读模式拦下的（与执行失败区分开）。
    let mut blocked_by_readonly: Option<String> = None;
    for stmt in stmts {
        // USE 拦截（与 db_exec_sql 一致）：MySQL 预处理协议执行 USE 必报 1295，
        // 且只读模式下 USE 属纯切库无副作用，先行放行由句柄层统一处理。
        if let Some(use_db) = crate::database::mysql::parse_use_statement(&stmt.sql) {
            // 裸 `USE`（无库名）是语法错误（Some(None) 约定由本层报错），
            // 不得与 use_database 的合法 None（清库）混同，否则静默重置
            // 当前库还报成功。
            let res = match use_db {
                Some(db) => conn_obj.use_database(Some(db.as_str())).await,
                None => Err(AppError::InvalidInput("USE 语句缺少库名".to_string())),
            };
            let err = res.err().map(|e| e.to_string());
            out.push(ScriptStmtResult {
                line: stmt.line,
                sql_preview: preview(&stmt.sql),
                affected: 0,
                error: err,
            });
            if out.last().and_then(|r| r.error.as_ref()).is_some() {
                // 切库失败同样首错即停。
                break;
            }
            continue;
        }
        // 只读校验（与 db_exec_sql 同一规则）。
        if read_only {
            if let Err(e) = enforce_read_only(&stmt.sql, kind) {
                blocked_by_readonly = Some(e.to_string());
                out.push(ScriptStmtResult {
                    line: stmt.line,
                    sql_preview: preview(&stmt.sql),
                    affected: 0,
                    error: Some(e.to_string()),
                });
                break;
            }
        }
        match conn_obj.execute(&stmt.sql, 1000).await {
            Ok(qr) => out.push(ScriptStmtResult {
                line: stmt.line,
                sql_preview: preview(&stmt.sql),
                affected: qr.affected,
                error: None,
            }),
            Err(e) => {
                out.push(ScriptStmtResult {
                    line: stmt.line,
                    sql_preview: preview(&stmt.sql),
                    affected: 0,
                    error: Some(e.to_string()),
                });
                // 首错即停：一条语句失败后不再执行后续语句。
                break;
            }
        }
    }
    audit_sql_script(&state, &conn_id, &out, blocked_by_readonly.as_deref(), read_only);
    Ok(out)
}

/// 审计：SQL 控制台里执行了一个脚本（见 [`crate::audit`]）。
///
/// 整个脚本记一条——脚本可能有上千条语句；每条语句的预览与影响行数放进详情
/// （最多前 200 条）。结果三分：被只读模式拦截（rejected / blocked）、有语句
/// 执行失败（error）、全部成功（ok）。
fn audit_sql_script(
    state: &AppState,
    conn_id: &str,
    results: &[ScriptStmtResult],
    blocked_by_readonly: Option<&str>,
    read_only: bool,
) {
    use crate::audit::{self, category, Event};
    let total = results.len();
    let first_error_line = results.iter().find(|r| r.error.is_some()).map(|r| r.line);
    let (result, approval): (&'static str, Option<&'static str>) =
        match (blocked_by_readonly, first_error_line) {
            (Some(_), _) => ("rejected", Some(audit::approval::BLOCKED)),
            (None, Some(_)) => ("error", None),
            (None, None) => ("ok", None),
        };
    let first = results
        .first()
        .map(|r| r.sql_preview.as_str())
        .unwrap_or("");
    audit::record(
        state,
        Event {
            category: category::SQL,
            source: "sql-console".into(),
            action: "execute_script".into(),
            target: audit::target_or("db", conn_id),
            summary: format!("执行脚本（{total} 条语句）：{first}"),
            detail: serde_json::json!({
                "statementCount": total,
                "readOnly": read_only,
                "blockedReason": blocked_by_readonly,
                "firstErrorLine": first_error_line,
                "statements": results
                    .iter()
                    .take(200)
                    .map(|r| serde_json::json!({
                        "line": r.line,
                        "sql": r.sql_preview,
                        "affected": r.affected,
                        "error": r.error,
                    }))
                    .collect::<Vec<_>>(),
            }),
            result,
            approval,
            duration_ms: None,
        },
    );
}

/// 语句预览（前 200 字符）。
fn preview(sql: &str) -> String {
    let mut p: String = sql.chars().take(200).collect();
    if sql.chars().count() > 200 {
        p.push('…');
    }
    p
}

// ===========================================================================
// SQL 文件导出 / 执行（source）
// ===========================================================================

/// 进行中的导出 / source：连接 id → (操作名, 取消令牌)。同一连接同时只允许一个——
/// 两个脚本在同一条连接上交错执行会互相干扰。[`db_cancel_sql_file`] 置位令牌。
static FILE_OPS: Lazy<Mutex<HashMap<String, (&'static str, CancellationToken)>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// 登记一个进行中的文件操作；该连接上已有操作在跑则报错。返回的守卫持有取消令牌，
/// drop（命令返回 / 被丢弃）时自动注销。
fn register_file_op(conn_id: &str, op: &'static str) -> AppResult<FileOpGuard> {
    let mut ops = FILE_OPS.lock();
    if ops.contains_key(conn_id) {
        return Err(AppError::InvalidInput(
            "该连接上已有一个导出 / 执行 SQL 文件的操作在进行，请等它结束或先停止".into(),
        ));
    }
    let token = CancellationToken::new();
    ops.insert(conn_id.to_string(), (op, token.clone()));
    Ok(FileOpGuard {
        conn_id: conn_id.to_string(),
        token,
    })
}

/// 进行中文件操作的守卫：drop 时取消令牌并从 [`FILE_OPS`] 移除。
///
/// 正常返回时操作已经结束，取消是空操作；命令 future 被丢弃（窗口关闭 / 重载）
/// 时才会起作用——SQLite 的脚本跑在阻塞线程池里，光丢掉 future 拦不住它继续
/// 执行后面的语句。
struct FileOpGuard {
    conn_id: String,
    token: CancellationToken,
}

impl Drop for FileOpGuard {
    fn drop(&mut self) {
        self.token.cancel();
        FILE_OPS.lock().remove(&self.conn_id);
    }
}

/// 进度事件节流：距上一帧 ≥200ms 才发（结束帧由调用方自己发）。
struct ProgressEmitter {
    app: AppHandle,
    conn_id: String,
    op: &'static str,
    last: Instant,
}

impl ProgressEmitter {
    fn new(app: AppHandle, conn_id: &str, op: &'static str) -> Self {
        Self {
            app,
            conn_id: conn_id.to_string(),
            op,
            last: Instant::now() - Duration::from_secs(1),
        }
    }

    fn tick(&mut self, done: u64, total: u64, affected: u64) {
        if self.last.elapsed() < Duration::from_millis(200) {
            return;
        }
        self.last = Instant::now();
        emit(
            &self.app,
            DB_FILE_PROGRESS,
            DbFileProgressEvent {
                conn_id: self.conn_id.clone(),
                op: self.op.to_string(),
                done,
                total,
                affected,
            },
        );
    }
}

/// 取连接句柄（enum 克隆，不持锁跨 await）。
fn conn_of(state: &AppState, conn_id: &str) -> AppResult<DbConnHandle> {
    state
        .db_conns
        .lock()
        .get(conn_id)
        .cloned()
        .ok_or_else(|| AppError::NotFound(format!("DB 连接 {conn_id} 不存在")))
}

/// 读 SQL 文件并按方言切分（同步 IO，调用方放在阻塞线程池里）。返回
/// `(文件字节数, 语句列表)`。
fn load_script(path: &str, kind: &str) -> AppResult<(u64, Vec<ScriptStatement>)> {
    let file = sqlfile::read_sql_script(path)?;
    let stmts = sqlfile::split_script(&file.text, kind);
    Ok((file.size_bytes, stmts))
}

/// 导出请求（前端表单）。字段语义见 [`sqlfile::ExportSpec`]。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSqlReq {
    /// 单表模式：表名（可带限定名）。与 `tables` / `sql` 三选一。
    pub table: Option<String>,
    /// 多表 / 整库模式：多张表名数组（可带限定名）。与 `table` / `sql` 三选一。
    pub tables: Option<Vec<String>>,
    /// 查询模式：一条只读查询。与 `table` / `tables` 三选一。
    pub sql: Option<String>,
    /// 查询模式必填：INSERT 的目标表名。
    pub insert_into: Option<String>,
    /// 单表模式可选：行过滤条件。
    pub filter: Option<String>,
    #[serde(default = "default_true")]
    pub with_ddl: bool,
    /// 表模式 + 含结构时：建表前是否写入 `DROP TABLE/VIEW IF EXISTS`。默认 true。
    #[serde(default = "default_true")]
    pub drop_table: bool,
    #[serde(default = "default_true")]
    pub with_data: bool,
}

fn default_true() -> bool {
    true
}

/// 导出结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSqlSummary {
    /// 导出对象描述（如 ``表 `app`.`orders` ``）。
    pub object: String,
    pub rows: u64,
    pub bytes: u64,
    pub elapsed_ms: u64,
}

/// 把一张表（结构 + 数据）或一条查询的结果导出为本地 SQL 文件。只读操作（查询 +
/// 写本地文件），只读模式下同样可用。进度经 `db:file_progress`（`op = "export"`）推送。
#[tauri::command]
pub async fn db_export_sql_file(
    conn_id: String,
    req: ExportSqlReq,
    path: String,
    state: State<'_, AppState>,
    app: AppHandle,
) -> AppResult<ExportSqlSummary> {
    let conn_obj = conn_of(&state, &conn_id)?;
    let guard = register_file_op(&conn_id, "export")?;
    let spec = sqlfile::ExportSpec {
        table: req.table,
        tables: req.tables,
        sql: req.sql,
        insert_into: req.insert_into,
        filter: req.filter,
        with_ddl: req.with_ddl,
        drop_table: req.drop_table,
        with_data: req.with_data,
    };
    let source = format!(
        "{}（{}）",
        crate::audit::target_or("db", &conn_id),
        conn_obj.kind()
    );
    let mut progress = ProgressEmitter::new(app, &conn_id, "export");
    let result = sqlfile::export_to_file(&conn_obj, &source, &spec, &path, &guard.token, |rows| {
        progress.tick(rows, 0, 0)
    })
    .await;
    audit_sql_file_export(&state, &conn_id, &path, &spec, &result);
    result.map(|s| ExportSqlSummary {
        object: s.object,
        rows: s.rows,
        bytes: s.bytes,
        elapsed_ms: s.elapsed_ms,
    })
}

/// 审计：SQL 控制台导出 SQL 文件（整表 / 查询结果写到了哪个本地路径）。
fn audit_sql_file_export(
    state: &AppState,
    conn_id: &str,
    path: &str,
    spec: &sqlfile::ExportSpec,
    result: &AppResult<sqlfile::ExportSummary>,
) {
    use crate::audit::{self, category, Event};
    let what = match (&spec.table, &spec.tables, &spec.sql) {
        (Some(t), _, _) => format!("表 {t}"),
        (_, Some(ts), _) => format!("{} 张表", ts.len()),
        (_, _, Some(_)) => "查询结果".to_string(),
        _ => "（未指定对象）".to_string(),
    };
    let summary = match result {
        Ok(s) => format!(
            "导出 {what} → {path}（{} 行，{}）",
            s.rows,
            sqlfile::human_bytes(s.bytes)
        ),
        Err(_) => format!("导出 {what} → {path}"),
    };
    audit::record(
        state,
        Event {
            category: category::SQL,
            source: "sql-console".into(),
            action: "export_sql_file".into(),
            target: audit::target_or("db", conn_id),
            summary,
            detail: serde_json::json!({
                "path": path,
                "table": spec.table,
                "tableCount": spec.tables.as_ref().map(Vec::len),
                "isQuery": spec.sql.is_some(),
                "filter": spec.filter,
                "withDdl": spec.with_ddl,
                "dropTable": spec.drop_table,
                "withData": spec.with_data,
                "rows": result.as_ref().ok().map(|s| s.rows),
                "bytes": result.as_ref().ok().map(|s| s.bytes),
                "error": result.as_ref().err().map(|e| e.to_string()),
            }),
            result: if result.is_ok() { "ok" } else { "error" },
            approval: None,
            duration_ms: result.as_ref().ok().map(|s| s.elapsed_ms),
        },
    );
}

/// 预检时的一条危险语句（`DROP` / `TRUNCATE` / 无 WHERE 的 `DELETE` 等）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFileDanger {
    pub line: u32,
    pub preview: String,
    pub reason: String,
}

/// SQL 文件预检结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFileCheck {
    pub statement_count: usize,
    pub size_bytes: u64,
    /// 只读模式下第一条不被允许的语句（含行号与原因）；`None` = 全部放行。
    pub read_only_blocked: Option<String>,
    pub danger_count: usize,
    /// 危险语句（最多前 50 条，总量见 `danger_count`）。
    pub dangers: Vec<SqlFileDanger>,
}

/// 预检本地 SQL 文件：读出、按方言切分、列出语句数 / 危险语句 / 只读模式是否放行。
/// 只做静态判定，不执行任何语句。文件读取在阻塞线程池。
#[tauri::command]
pub async fn db_check_sql_file(
    conn_id: String,
    path: String,
    state: State<'_, AppState>,
) -> AppResult<SqlFileCheck> {
    let kind = conn_of(&state, &conn_id)?.kind().to_string();
    tauri::async_runtime::spawn_blocking(move || -> AppResult<SqlFileCheck> {
        let (size_bytes, stmts) = load_script(&path, &kind)?;
        let check = sqlfile::inspect_script(&stmts);
        Ok(SqlFileCheck {
            statement_count: check.statement_count,
            size_bytes,
            read_only_blocked: check.read_only_blocked,
            danger_count: check.danger_count,
            dangers: check
                .dangers
                .into_iter()
                .map(|d| SqlFileDanger {
                    line: d.line,
                    preview: d.preview,
                    reason: d.reason,
                })
                .collect(),
        })
    })
    .await
    .map_err(|e| AppError::Storage(format!("读取 SQL 文件任务失败: {e}")))?
}

/// 一条语句执行失败的信息。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFileFailure {
    /// 语句序号（从 0 起）。
    pub index: usize,
    /// 语句在文件中的行号（1-based）。
    pub line: u32,
    /// 语句前 200 字符。
    pub preview: String,
    pub message: String,
}

/// source 的结果。**不会回滚**：失败或停止之前执行成功的语句已经生效。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSqlSummary {
    pub statement_count: usize,
    /// 执行成功的语句数。
    pub executed: usize,
    /// 执行成功的语句的影响行数合计。
    pub affected: u64,
    pub elapsed_ms: u64,
    pub cancelled: bool,
    /// 首条失败语句；`None` = 没有失败的语句。
    pub failure: Option<SqlFileFailure>,
}

/// 执行（source）本地 SQL 文件：在同一条独占连接上顺序执行、首错即停，可用
/// [`db_cancel_sql_file`] 停止。进度经 `db:file_progress`（`op = "source"`）推送。
///
/// `read_only`：只读模式下先整份复核，任何一条语句不被允许就整体拒绝（不会执行到
/// 一半才被拦下）。
#[tauri::command]
pub async fn db_source_sql_file(
    conn_id: String,
    path: String,
    read_only: bool,
    state: State<'_, AppState>,
    app: AppHandle,
) -> AppResult<SourceSqlSummary> {
    let conn_obj = conn_of(&state, &conn_id)?;
    let kind = conn_obj.kind().to_string();
    // 读文件 + 切分（可能上百 MB）放阻塞线程池。
    let path_to_load = path.clone();
    let (_, stmts) =
        tauri::async_runtime::spawn_blocking(move || load_script(&path_to_load, &kind))
            .await
            .map_err(|e| AppError::Storage(format!("读取 SQL 文件任务失败: {e}")))??;
    if stmts.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "SQL 文件 `{path}` 里没有可执行的语句"
        )));
    }
    let guard = register_file_op(&conn_id, "source")?;

    // 只读模式：整份脚本先复核，一条写操作都不执行。
    if read_only {
        if let Some((line, reason)) = stmts
            .iter()
            .find_map(|s| sqlfile::readonly_violation(&s.sql).map(|r| (s.line, r)))
        {
            let message = format!("第 {line} 行：{reason}");
            audit_sql_file_source(
                &state,
                &conn_id,
                &path,
                &stmts,
                None,
                read_only,
                Some(&message),
                true,
            );
            return Err(AppError::Auth(format!(
                "只读模式下不能执行这个文件：{message}（切换到读写模式后再试）"
            )));
        }
    }

    let started = Instant::now();
    let mut progress = ProgressEmitter::new(app, &conn_id, "source");
    let total = stmts.len() as u64;
    let outcome = sqlfile::source(&conn_obj, &stmts, &guard.token, |done, affected| {
        progress.tick(done as u64, total, affected)
    })
    .await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match outcome {
        Ok(o) => {
            audit_sql_file_source(
                &state,
                &conn_id,
                &path,
                &stmts,
                Some(&o),
                read_only,
                None,
                false,
            );
            Ok(SourceSqlSummary {
                statement_count: o.statement_count,
                executed: o.executed,
                affected: o.affected,
                elapsed_ms,
                cancelled: o.cancelled,
                failure: o.failure.map(|f| SqlFileFailure {
                    index: f.index,
                    line: f.line,
                    preview: f.preview,
                    message: f.message,
                }),
            })
        }
        Err(e) => {
            let message = e.to_string();
            audit_sql_file_source(
                &state,
                &conn_id,
                &path,
                &stmts,
                None,
                read_only,
                Some(&message),
                false,
            );
            Err(e)
        }
    }
}

/// 审计：SQL 控制台执行了一个 SQL 文件（整份文件记一条；语句预览最多前 20 条）。
///
/// 结果三分：被只读模式拦截（rejected / blocked）、有语句执行失败或没跑完
/// （error）、全部成功（ok）。被用户停止的记录里带 `cancelled`。
#[allow(clippy::too_many_arguments)]
fn audit_sql_file_source(
    state: &AppState,
    conn_id: &str,
    path: &str,
    stmts: &[ScriptStatement],
    outcome: Option<&sqlfile::SourceOutcome>,
    read_only: bool,
    error: Option<&str>,
    blocked: bool,
) {
    use crate::audit::{self, category, Event};
    let summary = match (outcome, blocked) {
        (Some(o), _) if o.cancelled => format!(
            "执行 SQL 文件 {path}（已停止：执行了 {}/{} 条）",
            o.executed, o.statement_count
        ),
        (Some(o), _) if o.failure.is_some() => {
            let f = o.failure.as_ref().expect("已判定存在失败语句");
            format!(
                "执行 SQL 文件 {path}（第 {} 条在第 {} 行失败）",
                f.index + 1,
                f.line
            )
        }
        (Some(o), _) => format!(
            "执行 SQL 文件 {path}（{} 条语句全部成功）",
            o.statement_count
        ),
        (None, true) => format!("执行 SQL 文件 {path}（只读模式拦截）"),
        (None, false) => format!("执行 SQL 文件 {path}"),
    };
    let failed = match outcome {
        Some(o) => o.failure.is_some() || o.cancelled,
        None => true,
    };
    audit::record(
        state,
        Event {
            category: category::SQL,
            source: "sql-console".into(),
            action: "source_sql_file".into(),
            target: audit::target_or("db", conn_id),
            summary,
            detail: serde_json::json!({
                "path": path,
                "statementCount": stmts.len(),
                "readOnly": read_only,
                "executed": outcome.map(|o| o.executed),
                "affected": outcome.map(|o| o.affected),
                "cancelled": outcome.map(|o| o.cancelled),
                "failure": outcome
                    .and_then(|o| o.failure.as_ref())
                    .map(|f| serde_json::json!({ "index": f.index, "line": f.line, "sql": f.preview, "error": f.message })),
                "error": error,
                "statements": stmts
                    .iter()
                    .take(20)
                    .map(|s| serde_json::json!({ "line": s.line, "sql": sqlfile::preview(&s.sql) }))
                    .collect::<Vec<_>>(),
            }),
            result: if blocked {
                "rejected"
            } else if failed {
                "error"
            } else {
                "ok"
            },
            approval: if blocked {
                Some(audit::approval::BLOCKED)
            } else {
                None
            },
            duration_ms: None,
        },
    );
}

/// 停止该连接上正在进行的导出 / 执行 SQL 文件（已执行的语句不回滚，导出会删除
/// 不完整的文件）。返回是否有正在进行的操作。
#[tauri::command]
pub fn db_cancel_sql_file(conn_id: String) -> bool {
    match FILE_OPS.lock().get(&conn_id) {
        Some((_, token)) => {
            token.cancel();
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::enforce_read_only;

    /// 控制台只读模式的最后一道闸门：数据修改 CTE / SELECT INTO 表 /
    /// nextval 必须按"只读模式不允许"拒绝。
    ///
    /// 历史缺陷（2026-11-25 审查 A1/P0）：主语句关键字是 SELECT，只读闸门
    /// 只看首关键字，删除在 CTE 体内被放行。
    #[test]
    fn enforce_read_only_rejects_query_shaped_writes() {
        for sql in [
            "WITH d AS (DELETE FROM users RETURNING *) SELECT count(*) FROM d",
            "WITH u AS (UPDATE accounts SET balance = 0 RETURNING id) SELECT * FROM u",
            "SELECT * INTO users_backup FROM users",
            "SELECT nextval('order_seq')",
            "WITH cte AS (SELECT 1) DELETE FROM t",
        ] {
            let err = enforce_read_only(sql, "postgres")
                .expect_err("只读模式必须拒绝查询形态的写操作");
            let msg = format!("{err}");
            assert!(msg.contains("只读模式不允许"), "错误信息应指明只读模式: {msg}");
        }

        // 只读查询与控制台多语句里的纯查询片段不能被误拒。
        assert!(enforce_read_only("SELECT * FROM users WHERE id = 1", "postgres").is_ok());
        assert!(enforce_read_only(
            "WITH c AS (SELECT 1 AS x) SELECT x FROM c",
            "postgres"
        )
        .is_ok());
        assert!(enforce_read_only(
            "SELECT ';' AS a; SELECT 2 AS b",
            "postgres"
        )
        .is_ok());
        // MySQL 的会话变量赋值不算写库。
        assert!(enforce_read_only("SELECT COUNT(*) INTO @cnt FROM t", "mysql").is_ok());
    }
}
