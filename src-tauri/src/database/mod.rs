//! 业务数据库（MySQL / PostgreSQL）连接管理。
//!
//! 注意：与 [`crate::storage::db`]（SQLite，存配置）区分。本模块管理对用户
//! 数据库服务的运行时连接，供 SQL 控制台和 AI 工具使用。
//!
//! - [`mysql`] / [`postgres`] / [`sqlite`]：各方言的连接与执行实现。
//! - [`DbConnHandle`]：统一句柄——按 profile 的 kind 包装具体连接，
//!   命令层 / AI 工具 / MCP 通过它无差别地执行 SQL 与元数据查询。
//! - [`script_split`]：SQL 脚本按语句切分（引号 / 注释 / 方言感知）。
//! - [`sqlfile`]：SQL 文件导出（dump）与执行（source），控制台与 DB MCP 共用。
pub mod mysql;
pub mod postgres;
pub mod profiles;
pub mod script_split;
pub mod sqlfile;
pub mod sqlite;

use std::sync::Arc;

use russh::client::Handle;
use serde::{Deserialize, Serialize};
use tokio::io::copy_bidirectional;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::database::script_split::ScriptStatement;
use crate::error::{AppError, AppResult};
use crate::ssh::client::ClientHandler;
use crate::ssh::session::ResolvedCredential;
use crate::state::AppState;
use crate::storage::db::DbConn;
use crate::storage::secure::CredentialVault;
use crate::storage::sessions_repo::Session;

pub use mysql::MySqlConn;
pub use postgres::PgConn;
pub use sqlite::SqliteConn;

/// 单次查询返回行数的硬上限（AI / MCP 工具链共用）。
///
/// 模型 / MCP 客户端传入的 limit 必须经 [`clamp_limit`] 钳制后再进执行层：
/// MySQL 路径按 limit 预分配行缓冲（`Vec::with_capacity(limit)`），无上限时
/// `limit=1e9` 会立即尝试预留约 24GB，分配失败触发 `handle_alloc_error`
/// 让整个进程 abort（不是可捕获的错误）。
pub const MAX_QUERY_ROWS: u32 = 1000;

/// 把调用方传入的 limit 钳制到 `[1, MAX_QUERY_ROWS]`，省略时用默认 100。
///
/// 不做裸 `as u32`：先按上限钳制再窄化，超界值不会截断绕过。
pub fn clamp_limit(requested: Option<u64>) -> u32 {
    const DEFAULT_LIMIT: u32 = 100;
    match requested {
        Some(n) => n.clamp(1, u64::from(MAX_QUERY_ROWS)) as u32,
        None => DEFAULT_LIMIT,
    }
}

/// 查询结果（命令返回 / 事件 payload 共用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryResult {
    pub columns: Vec<String>,
    /// 每行每列的值已 `to_string`；BLOB 等无法 decode 为 String 的列填 `"<binary>"`。
    pub rows: Vec<Vec<String>>,
    /// 非 SELECT 语句的影响行数（SELECT 为返回的行数）。
    pub affected: u64,
    /// 结果是否被 limit 截断（查询实际返回超过 limit 行时置 true）。
    ///
    /// `serde(default)` 保证旧前端/旧数据缺字段也能解析。
    #[serde(default)]
    pub truncated: bool,
}

// ===========================================================================
// 能力开关（强类型化）
// ===========================================================================

/// 方言能力描述：前端按它显隐 UI（结构页的注释列、自增按钮、建库入口等），
/// 是多厂商差异的**唯一**前端感知点——前端不写 `if kind ===`。
///
/// 只下发不回传（前端只读），仅 derive Serialize。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbCapabilities {
    /// 列是否支持 COMMENT。
    pub supports_comment: bool,
    /// 是否支持自增列。
    pub supports_auto_increment: bool,
    /// 是否支持 CREATE DATABASE（SQLite 单文件无库概念）。
    pub supports_create_database: bool,
    /// 是否支持多库浏览（同一连接列出并切换多个数据库）。
    pub multiple_databases: bool,
    /// 建表/改列 UI 的类型建议列表。
    pub column_types: &'static [&'static str],
}

/// MySQL 能力（基线）。
pub const MYSQL_CAPS: DbCapabilities = DbCapabilities {
    supports_comment: true,
    supports_auto_increment: true,
    supports_create_database: true,
    multiple_databases: true,
    column_types: &[
        "INT", "BIGINT", "VARCHAR(255)", "TEXT", "DATETIME", "TIMESTAMP", "DECIMAL(10,2)",
        "DOUBLE", "BOOLEAN", "JSON",
    ],
};

/// PostgreSQL 能力。
pub const POSTGRES_CAPS: DbCapabilities = DbCapabilities {
    supports_comment: true,
    supports_auto_increment: true, // SERIAL/IDENTITY
    supports_create_database: true,
    multiple_databases: false, // 连接绑定单库，切库需重连
    column_types: &[
        "INTEGER", "BIGINT", "SERIAL", "TEXT", "VARCHAR(255)", "TIMESTAMPTZ", "NUMERIC(10,2)",
        "DOUBLE PRECISION", "BOOLEAN", "JSONB", "UUID",
    ],
};

/// SQLite 能力。
pub const SQLITE_CAPS: DbCapabilities = DbCapabilities {
    supports_comment: false,
    supports_auto_increment: false, // INTEGER PRIMARY KEY 隐式 rowid，无独立语法
    supports_create_database: false,
    multiple_databases: false,
    column_types: &["INTEGER", "REAL", "TEXT", "BLOB", "NUMERIC", "BOOLEAN", "DATETIME"],
};

// ===========================================================================
// 标识符校验与引用（统一入口，防各方言实现漏检）
// ===========================================================================

/// 标识符统一校验：非空、≤128 字节、无 NUL/控制字符、不含 `..`、`/`、`\`
/// （防路径穿越与截断攻击；比各方言历史上的"仅字母数字下划线"更宽——允许
/// 合法的中文/点号表名，由引用转义兜底）。
pub fn validate_ident(name: &str) -> AppResult<()> {
    if name.is_empty() || name.len() > 128 {
        return Err(AppError::InvalidInput(format!("非法标识符（长度）: {name}")));
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '/' | '\\'))
    {
        return Err(AppError::InvalidInput(format!("非法标识符（控制符/路径符）: {name}")));
    }
    if name.contains("..") {
        return Err(AppError::InvalidInput(format!("非法标识符（..）: {name}")));
    }
    Ok(())
}

/// 标识符引用：先校验（[`validate_ident`]），再用给定引号字符包裹并转义
/// 内部同款引号（加倍）。MySQL/SQLite 反引号、PG 双引号、SQL Server 方括号。
pub fn quote_ident(name: &str, quote: char) -> AppResult<String> {
    validate_ident(name)?;
    let doubled = match quote {
        '`' => name.replace('`', "``"),
        '"' => name.replace('"', "\"\""),
        '\'' => name.replace('\'', "''"),
        _ => name.to_string(),
    };
    Ok(format!("{quote}{doubled}{quote}"))
}

// ===========================================================================
// 统一连接句柄
// ===========================================================================

/// 统一的业务数据库连接句柄：命令层 / AI 工具 / MCP 持有它执行 SQL，
/// 内部按 profile.kind 落到 MySQL 或 PostgreSQL 实现。
///
/// 用 enum 而非 trait 对象：方法集合小且稳定，enum 分发零开销、无
/// async-trait 装箱。内部是 `Arc`，克隆只复制引用。
#[derive(Clone)]
pub enum DbConnHandle {
    MySql(Arc<MySqlConn>),
    Postgres(Arc<PgConn>),
    Sqlite(Arc<SqliteConn>),
}

impl DbConnHandle {
    /// 数据库类型标识（与 profile.kind 归一化后的值一致）。
    pub fn kind(&self) -> &'static str {
        match self {
            Self::MySql(_) => "mysql",
            Self::Postgres(_) => "postgres",
            Self::Sqlite(_) => "sqlite",
        }
    }

    /// 方言能力（前端 UI 显隐的单一事实来源）。
    pub fn capabilities(&self) -> &'static DbCapabilities {
        match self {
            Self::MySql(_) => &MYSQL_CAPS,
            Self::Postgres(_) => &POSTGRES_CAPS,
            Self::Sqlite(_) => &SQLITE_CAPS,
        }
    }

    /// 生成分页浏览 SQL（"浏览模式"：只生成文本不执行，前端把它放进编辑器
    /// 执行；翻页重新生成——方言差异的收敛点）。
    ///
    /// MySQL/PG/SQLite：`LIMIT n [OFFSET m]`；未来 SQL Server 走
    /// `ORDER BY (SELECT NULL) OFFSET ... FETCH`。
    pub fn default_table_query(&self, table: &str, limit: u32, offset: u32) -> AppResult<String> {
        let limit = limit.clamp(1, 1000);
        // 限定名（db.table / schema.table）必须按点拆开**分段引用**——整体包进
        // 一对引号会被当成单个列名（老实现踩过的坑：MySQL `db.table` 整体反
        // 引号 → No database selected）。
        let quote_char = match self {
            Self::Postgres(_) => '"',
            _ => '`',
        };
        let parts: Vec<&str> = table.split('.').collect();
        if parts.is_empty() || parts.len() > 2 {
            return Err(AppError::InvalidInput(format!("非法表标识符: {table}")));
        }
        let mut q = Vec::with_capacity(parts.len());
        for p in parts {
            q.push(quote_ident(p, quote_char)?);
        }
        let quoted = q.join(".");
        let offset_clause = if offset > 0 {
            format!(" OFFSET {offset}")
        } else {
            String::new()
        };
        Ok(format!(
            "SELECT * FROM {quoted} LIMIT {limit}{offset_clause};"
        ))
    }

    /// 当前库（schema）。
    pub fn current_db(&self) -> Option<String> {
        match self {
            Self::MySql(c) => c.current_db(),
            Self::Postgres(c) => c.current_db(),
            // SQLite 单文件无库概念，用文件名展示。
            Self::Sqlite(c) => Some(
                std::path::Path::new(&c.path)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "main".into()),
            ),
        }
    }

    /// 执行一条 SQL。
    ///
    /// MySQL 自动带上连接的当前库（每条查询前 `USE \`db\``，pool 语义下
    /// 保证落在当前库）；PG 的库在连接层已确定（切库 = 重连）。
    pub async fn execute(&self, sql: &str, limit: u32) -> AppResult<QueryResult> {
        match self {
            Self::MySql(c) => {
                let db = c.current_db();
                c.execute(sql, limit, db.as_deref()).await
            }
            Self::Postgres(c) => c.execute(sql, limit).await,
            Self::Sqlite(c) => c.execute(sql, limit).await,
        }
    }

    /// 切换当前库：MySQL 仅记录 current_db（查询时自动 USE）；
    /// PostgreSQL 换库重连（pool 整体替换，失败保留旧连接）；
    /// SQLite 无库概念（幂等成功）。
    pub async fn use_database(&self, db: Option<&str>) -> AppResult<()> {
        match self {
            Self::MySql(c) => {
                if let Some(d) = db {
                    mysql::validate_database_identifier(d)?;
                }
                c.set_current_db(db.map(|s| s.to_string()));
                Ok(())
            }
            Self::Postgres(c) => c.use_database(db).await,
            Self::Sqlite(_) => Ok(()),
        }
    }

    /// 关闭连接（pool + 隧道）。
    pub async fn close(&self) {
        match self {
            Self::MySql(c) => c.close().await,
            Self::Postgres(c) => c.close().await,
            Self::Sqlite(c) => c.close().await,
        }
    }

    /// 导出用：流式读取 `sql` 的结果并转成 SQL 字面量，经 `tx` 发给写入端（见
    /// [`crate::database::sqlfile`]）。`db` 是连接的当前库（只有 MySQL 需要：
    /// 在独占连接上补一次 `USE`）。
    pub(crate) async fn dump_rows(
        &self,
        sql: &str,
        db: Option<&str>,
        tx: mpsc::Sender<sqlfile::DumpMsg>,
    ) -> AppResult<()> {
        match self {
            Self::MySql(c) => c.dump_rows(sql, db, tx).await,
            Self::Postgres(c) => c.dump_rows(sql, tx).await,
            Self::Sqlite(c) => c.dump_rows(sql, tx).await,
        }
    }

    /// 执行（source）用：在同一条独占连接上顺序执行语句、首错即停（见
    /// [`crate::database::sqlfile`]）。`on_done(已完成条数, 累计影响行数)` 每执行完
    /// 一条语句回调。
    pub(crate) async fn run_script(
        &self,
        stmts: &[ScriptStatement],
        cancel: &CancellationToken,
        on_done: impl FnMut(usize, u64),
    ) -> AppResult<sqlfile::ScriptRun> {
        match self {
            Self::MySql(c) => c.run_script(stmts, cancel, on_done).await,
            Self::Postgres(c) => c.run_script(stmts, cancel, on_done).await,
            Self::Sqlite(c) => c.run_script(stmts, cancel, on_done).await,
        }
    }

    // -----------------------------------------------------------------------
    // 元数据（命令层与 AI 工具共用，按方言生成 SQL）
    // -----------------------------------------------------------------------

    /// 列出服务器上所有可访问的数据库。
    pub async fn list_databases(&self) -> AppResult<Vec<String>> {
        match self {
            // SQLite 单文件即一个"库"，用文件名（去扩展名）展示。
            Self::Sqlite(_) => Ok(vec![self
                .current_db()
                .unwrap_or_else(|| "main".into())
                .trim_end_matches(".db")
                .trim_end_matches(".sqlite")
                .to_string()]),
            _ => {
                let sql = match self {
                    Self::MySql(_) => "SHOW DATABASES",
                    Self::Postgres(_) => {
                        "SELECT datname FROM pg_database \
                                          WHERE datallowconn AND NOT datistemplate ORDER BY 1"
                    }
                    Self::Sqlite(_) => unreachable!(),
                };
                let qr = self.execute(sql, 1_000).await?;
                Ok(qr.rows.into_iter().filter_map(|mut r| r.pop()).collect())
            }
        }
    }

    /// 列出表。
    ///
    /// MySQL：`SHOW TABLES [FROM db]`；PG：information_schema（表名以
    /// `schema.table` 返回，非当前库时临时连目标库查询）；SQLite：sqlite_master。
    pub async fn list_tables(&self, database: Option<&str>) -> AppResult<Vec<String>> {
        match self {
            Self::MySql(_) => {
                let sql = match database {
                    Some(db) => {
                        mysql::validate_database_identifier(db)?;
                        format!("SHOW TABLES FROM `{}`", db)
                    }
                    None => "SHOW TABLES".into(),
                };
                let qr = self.execute(&sql, 10_000).await?;
                Ok(qr.rows.into_iter().filter_map(|mut r| r.pop()).collect())
            }
            Self::Postgres(c) => c.list_tables(database, 10_000).await,
            Self::Sqlite(c) => c.list_tables().await,
        }
    }

    /// 表结构（MySQL `DESCRIBE`；PG information_schema，列名对齐
    /// Field/Type/Null/Default，便于前端与 AI 上下文统一消费）。
    ///
    /// `table` 支持 `db.table`（PG 为 `schema.table`）限定名或仅 `table`。
    pub async fn describe_table(&self, table: &str) -> AppResult<QueryResult> {
        match self {
            Self::MySql(_) => {
                let qualified = mysql::qualify_table_identifier(table)?;
                let sql = format!("DESCRIBE {qualified}");
                self.execute(&sql, 1000).await
            }
            Self::Postgres(_) => {
                let (schema_sql, table_lit) = pg_split_qualified(table)?;
                let sql = format!(
                    "SELECT column_name AS \"Field\", data_type AS \"Type\", \
                     is_nullable AS \"Null\", column_default AS \"Default\" \
                     FROM information_schema.columns \
                     WHERE lower(table_name) = lower('{table_lit}'){schema_sql} \
                     ORDER BY ordinal_position"
                );
                self.execute(&sql, 1000).await
            }
            Self::Sqlite(c) => c.describe_table(table).await,
        }
    }

    /// 列出视图（含 PG 物化视图）：供多表「仅数据」导出自动跳过视图，避免生成
    /// `INSERT INTO <视图>`。
    pub(crate) async fn list_views(&self, database: Option<&str>) -> AppResult<Vec<String>> {
        match self {
            Self::MySql(_) => {
                let sql = match database {
                    Some(db) => {
                        mysql::validate_database_identifier(db)?;
                        format!(
                            "SELECT TABLE_NAME FROM information_schema.VIEWS \
                             WHERE TABLE_SCHEMA = '{}' ORDER BY 1",
                            db.replace('\'', "''")
                        )
                    }
                    None => "SELECT TABLE_NAME FROM information_schema.VIEWS \
                             WHERE TABLE_SCHEMA = DATABASE() ORDER BY 1"
                        .into(),
                };
                let qr = self.execute(&sql, 10_000).await?;
                Ok(qr.rows.into_iter().filter_map(|mut r| r.pop()).collect())
            }
            Self::Postgres(_) => {
                let _ = database; // PG 的连接本身绑定单个库。
                let sql = "SELECT table_schema || '.' || table_name \
                           FROM information_schema.views \
                           WHERE table_schema NOT IN ('pg_catalog', 'information_schema') \
                           UNION \
                           SELECT schemaname || '.' || matviewname \
                           FROM pg_matviews \
                           WHERE schemaname NOT IN ('pg_catalog', 'information_schema') \
                           ORDER BY 1";
                let qr = self.execute(sql, 10_000).await?;
                Ok(qr.rows.into_iter().filter_map(|mut r| r.pop()).collect())
            }
            Self::Sqlite(_) => {
                let qr = self
                    .execute(
                        "SELECT name FROM sqlite_master WHERE type = 'view' ORDER BY name",
                        10_000,
                    )
                    .await?;
                Ok(qr.rows.into_iter().filter_map(|mut r| r.pop()).collect())
            }
        }
    }

    /// 获取建表 DDL（控制台表结构展示与 AI 拖表上下文）。
    ///
    /// MySQL `SHOW CREATE TABLE`；PG 按 pg_catalog 生成完整 DDL（列定义、序列默认值、
    /// 主键 / UNIQUE / CHECK / EXCLUDE / 外键约束、索引与表/列注释）；SQLite 读
    /// sqlite_master 原文。
    pub async fn table_ddl(&self, database: Option<&str>, table: &str) -> AppResult<String> {
        Ok(self.table_ddl_parts(database, table).await?.full_ddl())
    }

    /// 获取建表 DDL 及导出时要一并处理的附属对象（见 [`DdlParts`]）。[`Self::table_ddl`]
    /// 返回拼接后的完整 DDL；SQL 文件导出（[`crate::database::sqlfile`]）会按阶段写出：
    /// 序列在建表前、数据之后拨序列并建索引/注释、多表数据全部导完后统一加外键。
    pub(crate) async fn table_ddl_parts(
        &self,
        database: Option<&str>,
        table: &str,
    ) -> AppResult<DdlParts> {
        match self {
            Self::Sqlite(c) => Ok(DdlParts {
                ddl: c.table_ddl(table).await?,
                ..DdlParts::default()
            }),
            Self::MySql(_) => {
                // 严格的标识符白名单校验（与旧 db_show_create_table 一致）。
                let ident_ok = |s: &str| {
                    !s.is_empty()
                        && s.chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '$'))
                };
                if !ident_ok(table) {
                    return Err(AppError::InvalidInput(format!("非法表名: {table}")));
                }
                if let Some(db) = database {
                    if !ident_ok(db) {
                        return Err(AppError::InvalidInput(format!("非法库名: {db}")));
                    }
                }
                let qualified = match database {
                    Some(db) => format!("`{}`.`{}`", db, table),
                    None => format!("`{}`", table),
                };
                let sql = format!("SHOW CREATE TABLE {qualified}");
                let qr = self.execute(&sql, 1).await?;
                if qr.rows.is_empty() || qr.rows[0].len() < 2 {
                    return Ok(DdlParts {
                        ddl: format!("-- 无法获取 {qualified} 的建表语句"),
                        ..DdlParts::default()
                    });
                }
                Ok(DdlParts {
                    ddl: qr.rows[0][1].clone(),
                    ..DdlParts::default()
                })
            }
            Self::Postgres(_) => {
                let (schema_sql, table_lit) = pg_split_qualified(table)?;
                let _ = database; // PG 的表名自带 schema 前缀；database 由连接决定。
                // schema_sql 里的 table_schema 列只存在于 information_schema，
                // pg_catalog 侧需改用 pg_namespace.nspname 等价限定。
                let ns_sql = schema_sql.replace("table_schema", "n.nspname");
                // 限定名（schema.table）必须**分段引用**：整体包进一对双引号会被当成
                // 当前 schema 下一张叫 "schema.table" 的表（控制台的 PG 表节点就是
                // 限定名形式）。
                let table_sql = table
                    .split('.')
                    .map(quote_pg_ident)
                    .collect::<Vec<_>>()
                    .join(".");
                // 一次拿到对象 OID、真实 schema/表名、类型与视图定义：后续所有 catalog 查询
                // 直接按 OID 过滤，既快又不会因同名表跨 schema 或入参大小写不同匹配错对象。
                // relkind / attidentity 是 PG 内部的单字节 "char" 类型，必须 ::text 转文本。
                let kind_sql = format!(
                    "SELECT c.oid::text, n.nspname, c.relname, c.relkind::text, \
                            CASE WHEN c.relkind IN ('v', 'm') \
                                 THEN pg_get_viewdef(c.oid, true) ELSE NULL END AS viewdef \
                     FROM pg_class c \
                     JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE lower(c.relname) = lower('{table_lit}'){ns_sql} \
                     LIMIT 1"
                );
                let kinds_q = self.execute(&kind_sql, 1).await?;
                let (oid, real_schema, real_name, relkind, viewdef) = match kinds_q.rows.first() {
                    Some(r) => (
                        r.first().cloned().unwrap_or_default(),
                        r.get(1).cloned().unwrap_or_default(),
                        r.get(2).cloned().unwrap_or_default(),
                        r.get(3).cloned().unwrap_or_default(),
                        r.get(4).cloned().unwrap_or_default(),
                    ),
                    None => {
                        return Ok(DdlParts {
                            ddl: format!("-- 无法获取 {table_lit} 的建表语句（对象不存在）"),
                            ..DdlParts::default()
                        });
                    }
                };
                if oid.is_empty() || !oid.bytes().all(|b| b.is_ascii_digit()) {
                    return Ok(DdlParts {
                        ddl: format!("-- 无法获取 {table_lit} 的建表语句（对象 OID 无效）"),
                        ..DdlParts::default()
                    });
                }
                // 按数据库里的真实大小写重构 table_sql（与 pg_get_indexdef 等保持完全一致）：
                // 调用方带 schema 前缀时保留真实 schema，未带时用真实表名。
                let table_sql = if table.contains('.') && !real_schema.is_empty() {
                    format!(
                        "{}.{}",
                        quote_pg_ident(&real_schema),
                        quote_pg_ident(&real_name)
                    )
                } else if !real_name.is_empty() {
                    quote_pg_ident(&real_name)
                } else {
                    table_sql
                };

                // 独立索引（排除无效索引及主键 / UNIQUE / EXCLUDE 约束自带的底层索引，
                // 否则重建时会报索引重名或失败）与表/列注释：普通表、分区表、物化视图都复用。
                let fetch_indexes = |oid: &str| {
                    format!(
                        "SELECT pg_get_indexdef(i.indexrelid) \
                         FROM pg_index i \
                         LEFT JOIN pg_constraint con \
                           ON con.conindid = i.indexrelid AND con.conrelid = i.indrelid \
                         WHERE i.indrelid = {oid} \
                           AND i.indisvalid \
                           AND NOT i.indisprimary \
                           AND con.oid IS NULL \
                         ORDER BY i.indexrelid"
                    )
                };
                let fetch_obj_comment = |oid: &str| {
                    format!(
                        "SELECT d.description \
                         FROM pg_description d \
                         WHERE d.objoid = {oid} \
                           AND d.objsubid = 0 \
                           AND d.classoid = 'pg_class'::regclass \
                         LIMIT 1"
                    )
                };
                let fetch_col_comments = |oid: &str| {
                    format!(
                        "SELECT a.attname, d.description \
                         FROM pg_attribute a \
                         JOIN pg_description d \
                           ON d.objoid = a.attrelid \
                          AND d.objsubid = a.attnum \
                          AND d.classoid = 'pg_class'::regclass \
                         WHERE a.attrelid = {oid} \
                           AND a.attnum > 0 AND NOT a.attisdropped \
                         ORDER BY a.attnum"
                    )
                };

                if relkind == "v" || relkind == "m" {
                    let kw = if relkind == "m" {
                        "MATERIALIZED VIEW"
                    } else {
                        "VIEW"
                    };
                    let mut post_ddl = Vec::new();
                    if relkind == "m" {
                        let idxs = self.execute(&fetch_indexes(&oid), 1000).await?;
                        for r in &idxs.rows {
                            if let Some(def) = r.first().map(|s| s.trim()).filter(|s| !s.is_empty())
                            {
                                post_ddl.push(ensure_semicolon(def));
                            }
                        }
                    }
                    let obj_c = self.execute(&fetch_obj_comment(&oid), 1).await?;
                    if let Some(desc) = obj_c.rows.first().and_then(|r| r.first()) {
                        post_ddl.push(format!(
                            "COMMENT ON {kw} {table_sql} IS {};",
                            pg_quote_literal(desc)
                        ));
                    }
                    let col_c = self.execute(&fetch_col_comments(&oid), 1000).await?;
                    for r in &col_c.rows {
                        let col = r.first().map(String::as_str).unwrap_or("");
                        let desc = r.get(1).map(String::as_str).unwrap_or("");
                        if !col.is_empty() {
                            post_ddl.push(format!(
                                "COMMENT ON COLUMN {table_sql}.{} IS {};",
                                quote_pg_ident(col),
                                pg_quote_literal(desc)
                            ));
                        }
                    }
                    return Ok(DdlParts {
                        ddl: format!("CREATE {kw} {table_sql} AS\n{viewdef}"),
                        sequences: Vec::new(),
                        post_ddl,
                        foreign_keys: Vec::new(),
                        footer_note: None,
                    });
                }
                // r = 普通表，p = 分区表，u = 不日志表：按列结构生成。
                if !matches!(relkind.as_str(), "r" | "p" | "u") {
                    return Ok(DdlParts {
                        ddl: format!(
                            "-- 不支持导出 {table_lit} 的结构（对象类型为 `{relkind}`：\
                             外部表 / 序列 / 索引等没有可导出的建表语句，请用数据库自带工具）"
                        ),
                        ..DdlParts::default()
                    });
                }

                // 列定义（format_type 带长度，如 varchar(255)）。attidentity：自增列
                // （'a' = GENERATED ALWAYS / 'b' = BY DEFAULT），它们没有 pg_attrdef 行。
                let col_sql = format!(
                    "SELECT a.attname, format_type(a.atttypid, a.atttypmod) AS typ, \
                     a.attnotnull, pg_get_expr(ad.adbin, ad.adrelid) AS dflt, a.attidentity::text \
                     FROM pg_attribute a \
                     LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
                     WHERE a.attrelid = {oid} \
                       AND a.attnum > 0 AND NOT a.attisdropped \
                     ORDER BY a.attnum"
                );
                let cols = self.execute(&col_sql, 1000).await?;
                if cols.rows.is_empty() {
                    return Ok(DdlParts {
                        ddl: format!("-- 无法获取 {table_lit} 的建表语句（表不存在）"),
                        ..DdlParts::default()
                    });
                }

                // 约束：PRIMARY KEY / UNIQUE / CHECK / EXCLUDE 写进 CREATE TABLE 内部；
                // FOREIGN KEY 单独收集到 foreign_keys（导出时在所有表的数据导入后统一添加，
                // 避免自引用与多表循环外键依赖冲突）。
                let con_sql = format!(
                    "SELECT conname, contype::text, pg_get_constraintdef(oid, true) \
                     FROM pg_constraint \
                     WHERE conrelid = {oid} \
                       AND contype IN ('p', 'u', 'c', 'f', 'x') \
                     ORDER BY CASE contype::text \
                                WHEN 'p' THEN 1 \
                                WHEN 'u' THEN 2 \
                                WHEN 'c' THEN 3 \
                                WHEN 'x' THEN 4 \
                                ELSE 5 \
                              END, \
                              conname"
                );
                let cons = self.execute(&con_sql, 1000).await?;

                let mut lines: Vec<String> = Vec::with_capacity(cols.rows.len() + cons.rows.len());
                // 列默认值引用的序列（serial 列几乎必有）：导出时要 CREATE SEQUENCE，
                // 并在数据导入后把计数器拨到最大值之后，否则导入报序列不存在 /
                // 之后插入主键冲突。
                let mut sequences: Vec<DdlSequence> = Vec::new();
                for r in &cols.rows {
                    // r = [列名, 类型, notnull("true"/"false"), 默认值(可能空), attidentity]。
                    // postgres.rs::cell_to_string 把 BOOL 解码为 "true"/"false"（不是 psql 的
                    // "t"/"f"），此前只判 == "t" 导致所有 PG 表的 NOT NULL 约束全部丢失
                    // （2026-12 真实 PG 17 实测发现）。
                    let name = r.first().cloned().unwrap_or_default();
                    let typ = r.get(1).cloned().unwrap_or_default();
                    let not_null = matches!(r.get(2).map(String::as_str), Some("t" | "true"));
                    let dflt = r.get(3).cloned().unwrap_or_default();
                    let identity = matches!(r.get(4).map(String::as_str), Some("a" | "b"));
                    let mut line = format!("  {} {}", quote_pg_ident(&name), typ);
                    if identity {
                        // 自增列统一按 BY DEFAULT 重建：GENERATED ALWAYS 会让导出文件里
                        // 带显式 id 的 INSERT 失败。自增列隐含 NOT NULL，不能再写。
                        line.push_str(" GENERATED BY DEFAULT AS IDENTITY");
                    } else {
                        if not_null {
                            line.push_str(" NOT NULL");
                        }
                        if !dflt.is_empty() {
                            line.push_str(&format!(" DEFAULT {dflt}"));
                            if let Some(name_sql) = pg_default_sequence(&dflt) {
                                match sequences.iter_mut().find(|s| s.name_sql == name_sql) {
                                    Some(seq) => seq.columns.push(quote_pg_ident(&name)),
                                    None => sequences.push(DdlSequence {
                                        name_sql,
                                        columns: vec![quote_pg_ident(&name)],
                                        create: true,
                                    }),
                                }
                            }
                        }
                    }
                    lines.push(line);
                }
                // 自增列（IDENTITY）的隐式序列：目标库里随建表语句自动创建，文件里
                // 不能再 CREATE（会与建表语句冲突）；但数据导入后同样要拨计数器，
                // 否则导入的显式 id 之后的第一次自动编号会撞主键。
                let ident_sql = format!(
                    "SELECT a.attname, \
                            pg_get_serial_sequence(format('%I.%I', n.nspname, c.relname), a.attname) \
                     FROM pg_attribute a \
                     JOIN pg_class c ON c.oid = a.attrelid \
                     JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE a.attrelid = {oid} \
                       AND a.attnum > 0 AND NOT a.attisdropped AND a.attidentity IN ('a', 'b')"
                );
                let idents = self.execute(&ident_sql, 1000).await?;
                for r in &idents.rows {
                    let (col, seq) = (
                        r.first().cloned().unwrap_or_default(),
                        r.get(1).cloned().unwrap_or_default(),
                    );
                    if col.is_empty() || seq.is_empty() {
                        continue;
                    }
                    let name_sql = pg_quote_qualified(&seq);
                    if !sequences.iter().any(|s| s.name_sql == name_sql) {
                        sequences.push(DdlSequence {
                            name_sql,
                            columns: vec![quote_pg_ident(&col)],
                            create: false,
                        });
                    }
                }

                let mut foreign_keys: Vec<DdlForeignKey> = Vec::new();
                for r in &cons.rows {
                    let conname = r.first().map(String::as_str).unwrap_or("");
                    let contype = r.get(1).map(String::as_str).unwrap_or("");
                    let def = r.get(2).map(String::as_str).unwrap_or("").trim();
                    if conname.is_empty() || def.is_empty() {
                        continue;
                    }
                    let con_sql_ident = quote_pg_ident(conname);
                    if contype == "f" {
                        foreign_keys.push(DdlForeignKey {
                            table_sql: table_sql.clone(),
                            constraint_sql: con_sql_ident.clone(),
                            add_sql: format!(
                                "ALTER TABLE {table_sql} ADD CONSTRAINT {con_sql_ident} {def};"
                            ),
                        });
                    } else {
                        lines.push(format!("  CONSTRAINT {con_sql_ident} {def}"));
                    }
                }

                // 独立索引 + 表/列注释：放进 post_ddl（仅结构紧跟建表语句，含数据时放在数据导入后）。
                let mut post_ddl: Vec<String> = Vec::new();
                let idxs = self.execute(&fetch_indexes(&oid), 1000).await?;
                for r in &idxs.rows {
                    if let Some(def) = r.first().map(|s| s.trim()).filter(|s| !s.is_empty()) {
                        post_ddl.push(ensure_semicolon(def));
                    }
                }
                let obj_c = self.execute(&fetch_obj_comment(&oid), 1).await?;
                if let Some(desc) = obj_c.rows.first().and_then(|r| r.first()) {
                    post_ddl.push(format!(
                        "COMMENT ON TABLE {table_sql} IS {};",
                        pg_quote_literal(desc)
                    ));
                }
                let col_c = self.execute(&fetch_col_comments(&oid), 1000).await?;
                for r in &col_c.rows {
                    let col = r.first().map(String::as_str).unwrap_or("");
                    let desc = r.get(1).map(String::as_str).unwrap_or("");
                    if !col.is_empty() {
                        post_ddl.push(format!(
                            "COMMENT ON COLUMN {table_sql}.{} IS {};",
                            quote_pg_ident(col),
                            pg_quote_literal(desc)
                        ));
                    }
                }

                Ok(DdlParts {
                    ddl: format!("CREATE TABLE {} (\n{}\n);", table_sql, lines.join(",\n")),
                    sequences,
                    post_ddl,
                    foreign_keys,
                    footer_note: Some(
                        "-- 由 pg_catalog 生成（含约束/索引/外键/注释，不含触发器与权限）",
                    ),
                })
            }
        }
    }
}

/// 建表语句及导出时要一并处理的附属对象（见 [`DbConnHandle::table_ddl_parts`]）。
#[derive(Debug, Clone, Default)]
pub(crate) struct DdlParts {
    /// 建表主体语句（`CREATE TABLE` / `CREATE [MATERIALIZED] VIEW`）。
    pub ddl: String,
    /// 列默认值或自增列引用的序列（只有 PostgreSQL 会非空）。
    pub sequences: Vec<DdlSequence>,
    /// 建表（或数据导入）后附加的独立语句（PG：独立索引、表/列注释；每条已含分号）。
    pub post_ddl: Vec<String>,
    /// 外键约束（PG：导出时放在所有表的数据导入之后统一添加，避免跨表 / 自引用依赖报错）。
    pub foreign_keys: Vec<DdlForeignKey>,
    /// 仅用于「查看表结构」展示的尾部说明注释（导出 SQL 文件时不附带）。
    pub footer_note: Option<&'static str>,
}

impl DdlParts {
    /// 拼出用于展示 / AI 上下文的完整 DDL（主体 + 索引与注释 + 外键 + 尾部说明）。
    pub fn full_ddl(&self) -> String {
        let mut out = self.ddl.trim_end().to_string();
        if !self.post_ddl.is_empty() {
            out.push('\n');
            for stmt in &self.post_ddl {
                out.push('\n');
                out.push_str(stmt);
            }
        }
        if !self.foreign_keys.is_empty() {
            out.push('\n');
            for fk in &self.foreign_keys {
                out.push('\n');
                out.push_str(&fk.add_sql);
            }
        }
        if let Some(note) = self.footer_note {
            out.push('\n');
            out.push_str(note);
        }
        out
    }
}

/// PostgreSQL 外键约束（导出时延后添加；多表 DROP 时可提前用 `ALTER TABLE IF EXISTS … DROP CONSTRAINT IF EXISTS …` 解绑）。
#[derive(Debug, Clone)]
pub(crate) struct DdlForeignKey {
    /// 外键所在表（已引用）。
    pub table_sql: String,
    /// 约束名（已引用）。
    pub constraint_sql: String,
    /// 完整 `ALTER TABLE … ADD CONSTRAINT … FOREIGN KEY …;` 语句。
    pub add_sql: String,
}

impl DdlForeignKey {
    /// 安全解绑语句（目标库表或约束不存在时静默跳过，不会级联删无关对象）。
    pub fn drop_if_exists_sql(&self) -> String {
        format!(
            "ALTER TABLE IF EXISTS {} DROP CONSTRAINT IF EXISTS {};",
            self.table_sql, self.constraint_sql
        )
    }
}

/// 确保单条 SQL 结尾带分号。
fn ensure_semicolon(sql: &str) -> String {
    let t = sql.trim_end();
    if t.ends_with(';') {
        t.to_string()
    } else {
        format!("{t};")
    }
}

/// PostgreSQL 标准字符串字面量（单引号加倍；配合 `standard_conforming_strings = on`）。
fn pg_quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// PostgreSQL 列默认值里引用的序列（`DEFAULT nextval('seq'::regclass)`）。
#[derive(Debug, Clone)]
pub(crate) struct DdlSequence {
    /// 序列名，已规范化为 SQL 引用形式：不带 schema 的小写名加双引号（`"t_id_seq"`），
    /// 带 schema 的分段引用（`"s"."seq"`），原名里本就带引号的保持原样。
    pub name_sql: String,
    /// 本表里使用它的列（已引用），用来在数据导入后把序列拨到最大值之后。
    pub columns: Vec<String>,
    /// 导出文件里要不要显式 `CREATE SEQUENCE IF NOT EXISTS`：列默认值引用的序列
    /// 要（true）；自增列的隐式序列随建表语句创建，不要（false）。
    pub create: bool,
}

/// 从 PG 列默认值表达式里取出 `nextval('…'::regclass)` 引用的序列名（引用形式）。
///
/// 表达式文本来自 `pg_get_expr`：regclass 字面量不带引号时名字已折叠成小写，带引号
/// 或带 schema 时原样保留（`'"Mixed"'`、`'public.t_id_seq'`）。非 nextval 默认值
/// 返回 `None`。
fn pg_default_sequence(expr: &str) -> Option<String> {
    let marker = "nextval('";
    let start = expr.to_ascii_lowercase().find(marker)? + marker.len();
    let rest = expr.get(start..)?;
    let end = rest.find('\'')?;
    let raw = rest.get(..end)?;
    if raw.is_empty() {
        return None;
    }
    Some(pg_quote_qualified(raw))
}

/// 把 `pg_get_expr` / `pg_get_serial_sequence` 给出的对象名规范化为 SQL 引用形式：
/// 原名里带引号（`public."Mixed"`）的保持原样；否则各段折叠为小写后分别加双引号
/// （`kinds_id_seq` → `"kinds_id_seq"`，`public.kinds_id_seq` → `"public"."kinds_id_seq"`）。
fn pg_quote_qualified(raw: &str) -> String {
    if raw.contains('"') {
        raw.to_string()
    } else {
        raw.split('.')
            .map(quote_pg_ident)
            .collect::<Vec<_>>()
            .join(".")
    }
}

// ===========================================================================
// kind / 标识符辅助
// ===========================================================================

/// profile.kind 归一化：`postgres`/`postgresql`/`pg` → `postgres`；
/// `sqlite`/`sqlite3` → `sqlite`；其余（含历史空值）按 `mysql` 处理。
pub fn normalize_kind(kind: &str) -> &'static str {
    match kind.to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" | "pg" => "postgres",
        "sqlite" | "sqlite3" => "sqlite",
        _ => "mysql",
    }
}

/// 把 PG 表标识符（`table` 或 `schema.table`）拆为
/// （schema 过滤 SQL 片段, 表名字面量）。
///
/// 每段只允许 `[A-Za-z0-9_]`（与 MySQL 侧白名单一致），防止拼进
/// information_schema / `::regclass` 的字面量被注入。未限定 schema 时
/// 限定在 search_path 内（`current_schemas(false)`），避免命中系统表。
fn pg_split_qualified(table: &str) -> AppResult<(String, String)> {
    let parts: Vec<&str> = table.split('.').collect();
    if parts.is_empty() || parts.len() > 2 {
        return Err(AppError::InvalidInput(format!("非法表标识符: {table}")));
    }
    for p in &parts {
        if p.is_empty() || !p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(AppError::InvalidInput(format!("非法表标识符: {table}")));
        }
    }
    Ok(match parts.len() {
        1 => (
            " AND table_schema = ANY (current_schemas(false))".to_string(),
            parts[0].to_string(),
        ),
        _ => (
            format!(" AND lower(table_schema) = lower('{}')", parts[0]),
            parts[1].to_string(),
        ),
    })
}

/// PG 标识符双引号包裹（内部双引号转义，防标识符本身含 `"`）。
fn quote_pg_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

// ===========================================================================
// 凭据解析
// ===========================================================================

/// `credentials.enc_data` 解密后的明文 JSON 结构（数据库密码用）。
#[derive(Debug, Deserialize)]
struct DbCredentialData {
    kind: String,
    value: String,
}

/// 数据库密码凭据的合法 kind 集合。
/// - `mysql_password`：历史值（多数据库支持前全部 profile）；
/// - `db_password`：统一值（MySQL / PostgreSQL 共用）。
const DB_CRED_KINDS: [&str; 2] = ["mysql_password", "db_password"];

/// 从 `credentials` 表取出指定 id 的加密 blob，解密并解析为数据库密码。
///
/// 约定凭据 JSON 形如 `{"kind":"db_password","value":"<密码>"}`。
pub fn fetch_db_password(
    conn: &DbConn,
    cred_id: &str,
    vault: &CredentialVault,
) -> AppResult<String> {
    let enc_data: String = match conn.query_row(
        "SELECT enc_data FROM credentials WHERE id = ?1",
        rusqlite::params![cred_id],
        |r| r.get::<_, String>(0),
    ) {
        Ok(s) => s,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            return Err(AppError::NotFound(format!("凭据 {cred_id} 不存在")));
        }
        Err(e) => return Err(e.into()),
    };
    let blob = CredentialVault::decode_blob(&enc_data)?;
    let plain = vault.decrypt_str(&blob)?;
    let data: DbCredentialData = serde_json::from_str(&plain)?;
    if !DB_CRED_KINDS.contains(&data.kind.as_str()) {
        return Err(AppError::Auth(format!(
            "凭据类型不匹配：期望 {:?}，实际 {}",
            DB_CRED_KINDS,
            data.kind
        )));
    }
    Ok(data.value)
}

// ===========================================================================
// SSH 隧道（MySQL / PostgreSQL 共用）
// ===========================================================================

/// 建立到跳板机的 SSH 连接，并在本地随机端口起桥接 listener。
///
/// russh 的 channel 不是网络地址，sqlx 不能直接用：在 `127.0.0.1:0` 起
/// `TcpListener`，对每条入站 TCP 连接开一个新的 `channel_open_direct_tcpip`，
/// spawn `copy_bidirectional` 双向桥接。返回 (accept 循环句柄, 本地端口)，
/// 调用方连接本地端口即可透明走 SSH 隧道；连接关闭时 abort 句柄。
pub(crate) async fn open_ssh_tunnel(
    ssh_session_config: &Session,
    resolved_credential: ResolvedCredential,
    remote_host: &str,
    remote_port: u16,
    state: AppState,
) -> AppResult<(tokio::task::JoinHandle<()>, u16)> {
    // 1. 建立 SSH 连接。
    let handle = crate::ssh::client::connect_direct(
        &ssh_session_config.host,
        ssh_session_config.port,
        &ssh_session_config.username,
        &ssh_session_config.id,
        resolved_credential.auth_method,
        state,
    )
    .await?;

    // 2. 本地随机端口 listener。
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| AppError::Ssh(format!("绑定本地隧道监听失败: {}", e)))?;
    let local_port = listener
        .local_addr()
        .map_err(|e| AppError::Ssh(format!("获取本地端口失败: {}", e)))?
        .port();

    // handle 未实现 Clone，包成 Arc，accept 循环里每条入站连接克隆一份。
    let handle_arc: Arc<Handle<ClientHandler>> = Arc::new(handle);
    let remote_host = remote_host.to_string();
    let remote_port = remote_port as u32;

    let tunnel_handle = tokio::spawn(async move {
        loop {
            let accept = listener.accept().await;
            let (mut tcp, peer) = match accept {
                Ok(v) => v,
                Err(e) => {
                    log::warn!("数据库隧道 accept 失败: {}", e);
                    continue;
                }
            };

            let handle = handle_arc.clone();
            let remote_host = remote_host.clone();
            tokio::spawn(async move {
                let origin_host = peer.ip().to_string();
                let origin_port = peer.port() as u32;

                let channel = match handle
                    .channel_open_direct_tcpip(
                        remote_host.clone(),
                        remote_port,
                        origin_host,
                        origin_port,
                    )
                    .await
                {
                    Ok(c) => c,
                    Err(e) => {
                        log::warn!("数据库隧道 channel_open_direct_tcpip 失败: {}", e);
                        return;
                    }
                };

                let mut stream = channel.into_stream();
                if let Err(e) = copy_bidirectional(&mut tcp, &mut stream).await {
                    log::warn!("数据库隧道桥接出错: {}", e);
                }
            });
        }
    });

    Ok((tunnel_handle, local_port))
}

// ===========================================================================
// URL 编码（MySQL / PostgreSQL 共用）
// ===========================================================================

/// 对 URL 组件（用户名/密码/库名）做最小百分号编码。
///
/// 项目未引入 `percent-encoding` crate，这里手工处理一组常见字符即可。
/// 未列入的可打印 ASCII 原样保留。
pub(crate) fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'@' | b':' | b'#' | b'?' | b'/' | b'%' | b' ' | b'&' | b'+' | b'=' => {
                out.push('%');
                out.push_str(&format!("{:02X}", b));
            }
            // 非可打印 ASCII 或 > 127：UTF-8 字节按需编码。
            0x00..=0x1F | 0x7F..=0xFF => {
                out.push('%');
                out.push_str(&format!("{:02X}", b));
            }
            _ => out.push(b as char),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{ensure_semicolon, pg_default_sequence, pg_quote_literal, DdlForeignKey, DdlParts};

    /// 从 PG 列默认值里取 nextval 引用的序列名：不带引号的名字折叠成小写并加引号；
    /// 带引号 / 带 schema 的原样分段引用；非 nextval 的默认值不处理。
    #[test]
    fn pg_default_sequence_extracts_regclass_literal() {
        assert_eq!(
            pg_default_sequence("nextval('kinds_id_seq'::regclass)").as_deref(),
            Some("\"kinds_id_seq\"")
        );
        assert_eq!(
            pg_default_sequence("nextval('public.kinds_id_seq'::regclass)").as_deref(),
            Some("\"public\".\"kinds_id_seq\"")
        );
        // pg_get_expr 对需要引号的名字输出 '"MixedSeq"'::regclass，保持原样。
        assert_eq!(
            pg_default_sequence("NEXTVAL('\"MixedSeq\"'::regclass)").as_deref(),
            Some("\"MixedSeq\"")
        );
        assert_eq!(pg_default_sequence("'now'::text::timestamp"), None);
        assert_eq!(pg_default_sequence("NULL"), None);
    }

    /// PG 完整 DDL 拼接：主体 + 索引与注释 + 外键 + 尾部说明；外键安全解绑语句不带 CASCADE。
    #[test]
    fn ddl_parts_full_ddl_and_fk_drop() {
        assert_eq!(pg_quote_literal("a'b\\c"), "'a''b\\c'");
        assert_eq!(ensure_semicolon("CREATE INDEX i ON t (a)"), "CREATE INDEX i ON t (a);");
        assert_eq!(ensure_semicolon("CREATE INDEX i ON t (a); "), "CREATE INDEX i ON t (a);");

        let fk = DdlForeignKey {
            table_sql: "\"public\".\"orders\"".into(),
            constraint_sql: "\"orders_uid_fkey\"".into(),
            add_sql: "ALTER TABLE \"public\".\"orders\" ADD CONSTRAINT \"orders_uid_fkey\" FOREIGN KEY (uid) REFERENCES users(id);".into(),
        };
        assert_eq!(
            fk.drop_if_exists_sql(),
            "ALTER TABLE IF EXISTS \"public\".\"orders\" DROP CONSTRAINT IF EXISTS \"orders_uid_fkey\";"
        );
        let parts = DdlParts {
            ddl: "CREATE TABLE \"public\".\"orders\" (\n  \"id\" integer\n);".into(),
            sequences: Vec::new(),
            post_ddl: vec![
                "CREATE INDEX idx_orders_uid ON public.orders USING btree (uid);".into(),
                "COMMENT ON TABLE \"public\".\"orders\" IS '订单表';".into(),
            ],
            foreign_keys: vec![fk],
            footer_note: Some("-- 说明"),
        };
        let full = parts.full_ddl();
        assert!(full.contains("CREATE TABLE \"public\".\"orders\""));
        assert!(full.contains("CREATE INDEX idx_orders_uid"));
        assert!(full.contains("COMMENT ON TABLE \"public\".\"orders\" IS '订单表';"));
        assert!(full.contains("ALTER TABLE \"public\".\"orders\" ADD CONSTRAINT"));
        assert!(full.ends_with("-- 说明"));
    }
}
