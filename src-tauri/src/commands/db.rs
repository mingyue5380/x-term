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
//!
//! 所有在本模块内访问 SQLite 的命令一律 async + `spawn_blocking`：Tauri 的非
//! async 命令在**主线程**执行，取连接（池耗尽等待上限 5s）或 SQLite 写锁等待
//! （`busy_timeout` 5000ms）会直接冻结整个窗口。

use std::time::Instant;

use tauri::{AppHandle, Manager, State};

use crate::database::profiles::{list_db_profiles, upsert_db_profile, DbGroup, DbProfile};
use crate::database::DbConnHandle;
use crate::error::{AppError, AppResult};
use crate::events::{emit, DbQueryResultEvent, DB_QUERY_RESULT};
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
/// 避免"一处修了别处漏了"。
fn enforce_read_only(sql: &str, kind: &str) -> AppResult<()> {
    // 引号与注释感知切分（方言由 kind 决定）：字符串字面量/注释内的分号不是
    // 语句边界——裸 split(';') 会把 `WHERE c='a;b'` 的残段或注释里的后文切
    // 出来，首关键字判定必失败、误拒合法查询（如 `SELECT 1 -- note; later`）。
    for stmt in crate::database::script_split::top_level_fragments(sql, kind) {
        let s = stmt.trim();
        if s.is_empty() {
            continue;
        }
        // 先给副作用一个具体的错误原因（比"首关键字 SELECT 不允许"有用）。
        if let Some(reason) = crate::ai::tools::readonly_side_effect(s) {
            return Err(AppError::Auth(format!("只读模式不允许：{reason}")));
        }
        // 严格只读项（数据修改 CTE、nextval、advisory 锁）：主语句关键字是
        // SELECT 却带写副作用，`is_readonly_sql` 已判 false，这里先给出具体原因。
        if let Some(reason) = crate::ai::tools::strict_readonly_side_effect(s) {
            return Err(AppError::Auth(format!("只读模式不允许：{reason}")));
        }
        if !crate::ai::tools::is_readonly_sql(s) {
            let kw = s.split_whitespace().next().unwrap_or("?");
            return Err(AppError::Auth(format!(
                "只读模式不允许执行写操作（首关键字 {}）",
                kw
            )));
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
