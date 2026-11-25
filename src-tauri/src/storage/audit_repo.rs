//! 日志审计事件的记录与检索（`audit_events` 表，只追加）。
//!
//! 写入统一经 [`crate::audit::record`]（按设置过滤、脱敏、放阻塞线程池落库），
//! 本模块只负责 SQL。事件字段含义见 [`NewAuditEvent`]。

use rusqlite::types::Value as SqlValue;
use serde::{Deserialize, Serialize};

use crate::error::AppResult;
use crate::storage::db::DbConn;

/// 单次查询最多返回的条数（调用方传入更大的 limit 也按它截断）。
pub const MAX_PAGE_SIZE: u32 = 1000;

/// 一条审计事件。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEvent {
    pub id: i64,
    /// 发生时间（UTC ISO-8601，如 `2026-11-25T13:30:00.123Z`）。
    pub ts: String,
    /// 分类：`ai_tool`（AI 工具调用）| `mcp`（外部 MCP 调用）| `terminal`（终端命令）
    /// | `sql`（SQL 控制台）| `security`（安全事件）。
    pub category: String,
    /// 发起方，如 `ai:ssh` / `mcp:ssh` / `terminal` / `sql-console` / `system`。
    pub source: String,
    /// 动作：工具名、`exec`、`vault_unlock` 等。
    pub action: String,
    /// 操作对象：会话名、连接名、保险库等；没有明确对象时为 `-`。
    pub target: String,
    /// 一行摘要（列表里直接显示）。
    pub summary: String,
    /// 详情（JSON；完整命令 / 参数 / 输出头部等）。
    pub detail: Option<String>,
    /// 结果：`ok` | `error` | `rejected`。
    pub result: String,
    /// 审批方式：`manual`（人工确认）| `auto`（自动放行）| `rejected` | `timeout`
    /// | `cancelled` | `blocked`（被策略拦截）；不需要审批的操作为空。
    pub approval: Option<String>,
    pub duration_ms: Option<i64>,
}

/// 待写入的事件（`id` / `ts` 由 [`insert`] 补齐）。
#[derive(Debug, Clone)]
pub struct NewAuditEvent {
    pub category: String,
    pub source: String,
    pub action: String,
    pub target: String,
    pub summary: String,
    pub detail: Option<String>,
    pub result: String,
    pub approval: Option<String>,
    pub duration_ms: Option<u64>,
}

/// 查询过滤条件。空字段不过滤。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AuditFilter {
    /// 分类（多选，任一匹配）。
    pub categories: Vec<String>,
    pub result: Option<String>,
    pub approval: Option<String>,
    /// 精确匹配操作对象。
    pub target: Option<String>,
    /// 关键字：匹配摘要或详情（`%` / `_` 按字面处理）。
    pub keyword: Option<String>,
    /// 起止时间（ISO-8601），与 `ts` 按字符串比较，闭区间。
    pub since: Option<String>,
    pub until: Option<String>,
    /// 游标：只取 `id` 小于它的记录（向下翻页）。
    pub before_id: Option<i64>,
    pub limit: Option<u32>,
}

/// LIKE 通配符转义：用户搜 "%" / "_" 时按字面匹配（与 history_repo 的检索一致）。
fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// 拼接 WHERE 子句与参数（`count` / `list` / `distinct_targets` 共用）。
fn build_where(f: &AuditFilter) -> (String, Vec<SqlValue>) {
    let mut sql = String::from(" WHERE 1=1");
    let mut params: Vec<SqlValue> = Vec::new();

    if !f.categories.is_empty() {
        let placeholders = f.categories.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        sql.push_str(&format!(" AND category IN ({placeholders})"));
        params.extend(
            f.categories
                .iter()
                .map(|c| SqlValue::Text(c.clone())),
        );
    }
    let mut eq = |column: &str, v: &Option<String>| {
        if let Some(v) = v.as_deref().filter(|s| !s.is_empty()) {
            sql.push_str(&format!(" AND {column} = ?"));
            params.push(SqlValue::Text(v.to_string()));
        }
    };
    eq("result", &f.result);
    eq("approval", &f.approval);
    eq("target", &f.target);

    if let Some(k) = f.keyword.as_deref().filter(|s| !s.is_empty()) {
        let pattern = format!("%{}%", escape_like(k));
        sql.push_str(" AND (summary LIKE ? ESCAPE '\\' OR detail LIKE ? ESCAPE '\\')");
        params.push(SqlValue::Text(pattern.clone()));
        params.push(SqlValue::Text(pattern));
    }
    if let Some(v) = f.since.as_deref().filter(|s| !s.is_empty()) {
        sql.push_str(" AND ts >= ?");
        params.push(SqlValue::Text(v.to_string()));
    }
    if let Some(v) = f.until.as_deref().filter(|s| !s.is_empty()) {
        sql.push_str(" AND ts <= ?");
        params.push(SqlValue::Text(v.to_string()));
    }
    if let Some(before) = f.before_id {
        sql.push_str(" AND id < ?");
        params.push(SqlValue::Integer(before));
    }
    (sql, params)
}

/// 插入一条事件，返回它的 id。`ts` 取当前 UTC 时间。
pub fn insert(conn: &DbConn, ev: &NewAuditEvent) -> AppResult<i64> {
    let ts = crate::audit::now_ts();
    conn.execute(
        "INSERT INTO audit_events \
         (ts, category, source, action, target, summary, detail, result, approval, duration_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        rusqlite::params![
            ts,
            ev.category,
            ev.source,
            ev.action,
            ev.target,
            ev.summary,
            ev.detail,
            ev.result,
            ev.approval,
            ev.duration_ms.map(|d| d as i64),
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// 按条件查询，新→旧；`before_id` 用于向下翻页。
pub fn list(conn: &DbConn, f: &AuditFilter) -> AppResult<Vec<AuditEvent>> {
    let (where_sql, mut params) = build_where(f);
    let mut sql = String::from(
        "SELECT id, ts, category, source, action, target, summary, detail, result, approval, duration_ms \
         FROM audit_events",
    );
    sql.push_str(&where_sql);
    sql.push_str(" ORDER BY id DESC LIMIT ?");
    params.push(SqlValue::Integer(page_size(f.limit) as i64));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params), row_to_event)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 满足条件的记录总数（游标只影响翻页，不计入）。
pub fn count(conn: &DbConn, f: &AuditFilter) -> AppResult<i64> {
    let f = AuditFilter {
        before_id: None,
        ..f.clone()
    };
    let (where_sql, params) = build_where(&f);
    let sql = format!("SELECT COUNT(*) FROM audit_events{where_sql}");
    let n = conn.query_row(&sql, rusqlite::params_from_iter(params), |r| r.get(0))?;
    Ok(n)
}

/// 最近出现过的操作对象（按最近一次出现排序，最多 200 个），供筛选下拉使用。
pub fn distinct_targets(conn: &DbConn) -> AppResult<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT target FROM audit_events \
         WHERE target <> '-' \
         GROUP BY target ORDER BY MAX(id) DESC LIMIT 200",
    )?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 删除记录：`before` 为 `Some` 时只删早于该时间的，为 `None` 时全部删除。返回删除条数。
pub fn delete_before(conn: &DbConn, before: Option<&str>) -> AppResult<usize> {
    let n = match before.filter(|s| !s.is_empty()) {
        Some(before) => conn.execute(
            "DELETE FROM audit_events WHERE ts < ?1",
            rusqlite::params![before],
        )?,
        None => conn.execute("DELETE FROM audit_events", [])?,
    };
    Ok(n)
}

fn page_size(limit: Option<u32>) -> u32 {
    limit.unwrap_or(200).clamp(1, MAX_PAGE_SIZE)
}

fn row_to_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<AuditEvent> {
    Ok(AuditEvent {
        id: row.get(0)?,
        ts: row.get(1)?,
        category: row.get(2)?,
        source: row.get(3)?,
        action: row.get(4)?,
        target: row.get(5)?,
        summary: row.get(6)?,
        detail: row.get(7)?,
        result: row.get(8)?,
        approval: row.get(9)?,
        duration_ms: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::db::run_migrations;

    /// 内存库 + 建表，返回池化连接（仓储函数的入参类型）。
    fn mem_conn() -> DbConn {
        let pool = r2d2::Pool::builder()
            .max_size(1)
            .build(r2d2_sqlite::SqliteConnectionManager::memory())
            .unwrap();
        let conn = pool.get().unwrap();
        run_migrations(&conn).unwrap();
        conn
    }

    fn ev(category: &str, summary: &str, result: &str) -> NewAuditEvent {
        NewAuditEvent {
            category: category.into(),
            source: "test".into(),
            action: "exec".into(),
            target: "host-a".into(),
            summary: summary.into(),
            detail: Some(format!("{{\"summary\":\"{summary}\"}}")),
            result: result.into(),
            approval: None,
            duration_ms: Some(1),
        }
    }

    #[test]
    fn list_orders_newest_first_and_filters_by_category() {
        let conn = mem_conn();
        insert(&conn, &ev("terminal", "ls", "ok")).unwrap();
        insert(&conn, &ev("sql", "SELECT 1", "ok")).unwrap();
        insert(&conn, &ev("ai_tool", "exec_ssh df -h", "ok")).unwrap();

        let all = list(&conn, &AuditFilter::default()).unwrap();
        assert_eq!(all.len(), 3);
        // 新→旧
        assert_eq!(all[0].summary, "exec_ssh df -h");
        assert_eq!(all[2].summary, "ls");

        let f = AuditFilter {
            categories: vec!["terminal".into(), "sql".into()],
            ..Default::default()
        };
        let rows = list(&conn, &f).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.category != "ai_tool"));
    }

    /// 关键字同时匹配摘要与详情，且 % 不被当成通配符。
    #[test]
    fn keyword_matches_summary_or_detail_and_escapes_wildcards() {
        let conn = mem_conn();
        insert(&conn, &ev("sql", "SELECT * FROM t", "ok")).unwrap();
        insert(&conn, &ev("terminal", "echo 50%", "ok")).unwrap();

        let f = |kw: &str| AuditFilter {
            keyword: Some(kw.into()),
            ..Default::default()
        };
        assert_eq!(list(&conn, &f("FROM")).unwrap().len(), 1);
        // 单独的 "%" 只命中含字面百分号的那条（"SELECT * FROM t" 不含）。
        assert_eq!(list(&conn, &f("%")).unwrap().len(), 1);
        assert_eq!(list(&conn, &f("zzz%")).unwrap().len(), 0);
    }

    /// 游标翻页：每页按 id 降序取，不重不漏。
    #[test]
    fn cursor_paging_is_stable() {
        let conn = mem_conn();
        for i in 0..5 {
            insert(&conn, &ev("terminal", &format!("cmd-{i}"), "ok")).unwrap();
        }
        let first = list(&conn, &AuditFilter { limit: Some(2), ..Default::default() }).unwrap();
        assert_eq!(first.iter().map(|e| e.summary.as_str()).collect::<Vec<_>>(), ["cmd-4", "cmd-3"]);
        let second = list(
            &conn,
            &AuditFilter { limit: Some(2), before_id: Some(first[1].id), ..Default::default() },
        )
        .unwrap();
        assert_eq!(second.iter().map(|e| e.summary.as_str()).collect::<Vec<_>>(), ["cmd-2", "cmd-1"]);
        assert_eq!(count(&conn, &AuditFilter::default()).unwrap(), 5);
    }

    #[test]
    fn delete_respects_cutoff_and_returns_count() {
        let conn = mem_conn();
        insert(&conn, &ev("terminal", "a", "ok")).unwrap();
        assert_eq!(delete_before(&conn, Some("2999-01-01T00:00:00.000Z")).unwrap(), 1);
        insert(&conn, &ev("terminal", "b", "ok")).unwrap();
        assert_eq!(delete_before(&conn, None).unwrap(), 1);
        assert_eq!(count(&conn, &AuditFilter::default()).unwrap(), 0);
    }
}
