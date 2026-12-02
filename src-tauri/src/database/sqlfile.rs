//! SQL 文件导出（dump）与执行（source）。
//!
//! SQL 控制台与 DB MCP 共用同一套引擎，两者只是入口不同（控制台见
//! `commands::db::db_export_sql_file` / `db_source_sql_file`，MCP 见
//! `mcp::exec::export_sql` / `source_sql`）。
//!
//! # 导出
//! [`export_to_file`]：把一张表（结构 + 数据）或一条只读查询的结果写成 SQL 文件
//! （`DROP TABLE IF EXISTS` / `CREATE TABLE` + 多行 `INSERT`）。数据行在一条
//! **独占连接**上以文本协议流式读取（见各方言的 `dump_rows`）：不受查询的
//! 1000 行上限约束，内存占用与表大小无关。
//!
//! 取值走原始字节而不是控制台展示用的字符串：展示层把 NULL 与空串都输出成
//! 空串、BLOB 做 lossy 解码，拿来生成 INSERT 会丢数据。这里按列类型分类
//! （[`ColKind`]）：数值列原样不加引号、二进制列转十六进制字面量、NULL 保留、
//! 文本按方言转义。
//!
//! # 执行（source）
//! [`source`]：按方言把脚本切成语句，在**同一条独占连接**上顺序执行、首错即停。
//! 会话状态（`SET FOREIGN_KEY_CHECKS` / `SQL_MODE` / 事务 / 临时表）在语句之间
//! 保持——连接池下逐条取连接执行会把这些状态丢在别的连接上，dump 文件头尾的
//! `SET` 也就失效了。连接用完即关闭而不是归还连接池：脚本改过的会话变量不会
//! 泄漏给之后的查询。
//!
//! # 安全
//! - 本地路径不做沙箱（与 SSH MCP 的文件工具一致）：MCP 侧任何运行模式下都强制
//!   人工确认，确认卡片显示完整本地路径。
//! - 导出的查询恒按只读校验（[`readonly_violation`]）。
//! - 文件大小上限 [`MAX_SQL_FILE_BYTES`]；编码只接受 UTF-8——不做猜测转码，
//!   避免 GBK / latin1 文件被当成 UTF-8 导入后静默写出乱码数据。

use std::path::Path;
use std::time::{Duration, Instant};

use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{mysql, normalize_kind, DbConnHandle};
use crate::database::script_split::{
    split_sql_script, strip_leading_comments, top_level_fragments, ScriptStatement,
};
use crate::error::{AppError, AppResult};

// ===========================================================================
// 常量
// ===========================================================================

/// source / check 接受的 SQL 文件大小上限。整个文件读进内存再切分（切分器是
/// 整文件状态机），超过这个量级的导入请改用数据库自带工具。
pub const MAX_SQL_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// 单条 INSERT 语句最多攒多少行。多行 INSERT 与 mysqldump 同理：一行一条语句
/// 则往返次数与行数相同、导入很慢；语句太大又可能超过服务器的
/// `max_allowed_packet`（MySQL 默认 64 MB，这里留足两个数量级的余量）。
const MAX_ROWS_PER_INSERT: usize = 500;
/// 单条 INSERT 语句的字节上限（含转义后的字面量）。单行自身就超过上限时独占
/// 一条语句，不再拆分。
const MAX_BYTES_PER_INSERT: usize = 512 * 1024;
/// 写文件的缓冲区大小。
const FILE_BUF_BYTES: usize = 256 * 1024;
/// 导出时流式读取的行通道容量（生产端与写文件端之间的背压窗口）。
const DUMP_CHANNEL_CAPACITY: usize = 64;
/// 导出循环每隔这么久检查一次取消（行到达时会立即处理，这里只是兜底）。
const CANCEL_POLL: Duration = Duration::from_millis(200);
/// 导出进度的回调间隔。
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);
/// 文件检查时最多列出多少条危险语句（总量另计入 [`ScriptCheck::danger_count`]）。
const MAX_DANGERS_LISTED: usize = 50;

// ===========================================================================
// 方言与字面量
// ===========================================================================

/// 导出文件的 SQL 方言（与来源库一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    MySql,
    Postgres,
    Sqlite,
}

impl Dialect {
    /// 按 profile.kind（归一化后的值）取方言。
    pub fn of(kind: &str) -> Self {
        match normalize_kind(kind) {
            "postgres" => Self::Postgres,
            "sqlite" => Self::Sqlite,
            _ => Self::MySql,
        }
    }

    fn kind_name(self) -> &'static str {
        match self {
            Self::MySql => "mysql",
            Self::Postgres => "postgres",
            Self::Sqlite => "sqlite",
        }
    }

    /// 标识符引用字符（MySQL 反引号；PostgreSQL / SQLite 双引号）。
    fn quote_char(self) -> char {
        match self {
            Self::MySql => '`',
            _ => '"',
        }
    }
}

/// 列的导出分类：决定服务器渲染的文本值如何写成字面量。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColKind {
    /// 数值：原样不加引号。
    Number,
    /// 文本 / 日期 / JSON 等：按方言转义后加引号。
    String,
    /// 二进制：转十六进制字面量（文本协议下是原始字节，不是十六进制文本）。
    Binary,
}

/// 导出时读到的一个单元格（服务器渲染的原始值，尚未转义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawCell<'a> {
    Null,
    Text(&'a str),
    Bytes(&'a [u8]),
}

/// 流式导出时方言层发给写入端的消息。有数据行时先发一次 [`DumpMsg::Columns`]
/// （列名取自第一行的结果集元数据；MySQL / PG 在 0 行时拿不到列名，也就不需要）。
#[derive(Debug)]
pub enum DumpMsg {
    Columns(Vec<String>),
    /// 一行的各列字面量（已按方言转义，顺序与列一致）。
    Row(Vec<String>),
}

/// MySQL 列类型名（sqlx `TypeInfo::name()`，如 `INT` / `TEXT` / `BLOB`）→ 导出分类。
pub fn mysql_col_kind(type_name: &str) -> ColKind {
    match type_name {
        "BOOLEAN" | "TINYINT" | "TINYINT UNSIGNED" | "SMALLINT" | "SMALLINT UNSIGNED" | "INT"
        | "INT UNSIGNED" | "MEDIUMINT" | "MEDIUMINT UNSIGNED" | "BIGINT" | "BIGINT UNSIGNED"
        | "FLOAT" | "DOUBLE" | "DECIMAL" | "YEAR" => ColKind::Number,
        "BIT" | "GEOMETRY" | "BINARY" | "VARBINARY" | "TINYBLOB" | "BLOB" | "MEDIUMBLOB"
        | "LONGBLOB" => ColKind::Binary,
        // 其余（CHAR / VARCHAR / TEXT / ENUM / SET / JSON / 日期时间）是文本协议下
        // 服务器渲染的字符串：加引号后对同类型列恒合法。
        _ => ColKind::String,
    }
}

/// PostgreSQL 列类型名（sqlx `TypeInfo::name()`，如 `INT8` / `TEXT` / `BYTEA`）→
/// 导出分类。只有数值不加引号；其余一律按标准 SQL 字符串写出——PG 接受带引号的
/// 文本输入（含 `BYTEA` 的 `\x…`、数组 `{…}`、`NaN` / `Infinity`）。
pub fn pg_col_kind(type_name: &str) -> ColKind {
    match type_name {
        "INT2" | "INT4" | "INT8" | "FLOAT4" | "FLOAT8" | "NUMERIC" | "OID" => ColKind::Number,
        _ => ColKind::String,
    }
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

/// 文本是否是干净的数值字面量（允许正负号、小数点、科学计数法）。
fn looks_numeric(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E'))
}

/// 按方言把文本转义成单引号字符串字面量（含两侧引号）。
fn quote_string(dialect: Dialect, s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    match dialect {
        // MySQL：反斜杠转义，与 mysqldump 一致地处理 NUL / 换行 / 回车 / Ctrl-Z。
        // 依赖文件头把 SQL_MODE 固定为不含 NO_BACKSLASH_ESCAPES（见 session_prelude）。
        Dialect::MySql => {
            for c in s.chars() {
                match c {
                    '\0' => out.push_str("\\0"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\x1a' => out.push_str("\\Z"),
                    '\'' => out.push_str("\\'"),
                    '\\' => out.push_str("\\\\"),
                    _ => out.push(c),
                }
            }
        }
        // PostgreSQL / SQLite：标准 SQL（单引号加倍）。PG 的文件头已设
        // standard_conforming_strings = on，反斜杠是字面量。
        _ => {
            for c in s.chars() {
                if c == '\'' {
                    out.push_str("''")
                } else {
                    out.push(c)
                }
            }
        }
    }
    out.push('\'');
    out
}

fn hex_literal(dialect: Dialect, bytes: &[u8]) -> String {
    match dialect {
        Dialect::MySql => format!("0x{}", hex(bytes)),
        // PG 的 BYTEA 十六进制输入格式；作为字符串写出（依赖文件头的
        // standard_conforming_strings = on，反斜杠不被当作转义）。
        Dialect::Postgres => format!("'\\x{}'", hex(bytes)),
        // SQLite 里 0x… 是整数，BLOB 字面量只能写 X'…'。
        Dialect::Sqlite => format!("X'{}'", hex(bytes)),
    }
}

/// 把一个单元格写成 SQL 字面量。
pub fn literal(dialect: Dialect, kind: ColKind, cell: RawCell<'_>) -> String {
    match cell {
        RawCell::Null => "NULL".to_string(),
        // 二进制列即使恰好转成了合法 UTF-8 也必须按字节写出：它是 BLOB 而不是文本。
        RawCell::Text(s) if kind == ColKind::Binary => hex_literal(dialect, s.as_bytes()),
        RawCell::Text(s) if kind == ColKind::Number && looks_numeric(s) => s.to_string(),
        RawCell::Text(s) => quote_string(dialect, s),
        RawCell::Bytes(b) => hex_literal(dialect, b),
    }
}

/// MySQL 行的某一列 → 字面量。走原始字节（`try_get_unchecked` 跳过 sqlx 的类型
/// 兼容检查）：NULL 保留，合法 UTF-8 按文本、否则按字节。
pub fn mysql_literal(kind: ColKind, row: &sqlx::mysql::MySqlRow, idx: usize) -> String {
    use sqlx::{Row, ValueRef};
    let cell = match row.try_get_raw(idx) {
        Ok(raw) if !raw.is_null() => match row.try_get_unchecked::<&str, _>(idx) {
            Ok(s) => RawCell::Text(s),
            // 文本类列出现非法 UTF-8（理论上不会：连接字符集是 utf8mb4）→ 按字节
            // 写十六进制，插入同类型列时原样还原。
            Err(_) => match row.try_get_unchecked::<&[u8], _>(idx) {
                Ok(b) => RawCell::Bytes(b),
                Err(_) => RawCell::Null,
            },
        },
        _ => RawCell::Null,
    };
    literal(Dialect::MySql, kind, cell)
}

/// PostgreSQL 行的某一列 → 字面量。简单查询协议下值恒为文本格式。
pub fn pg_literal(kind: ColKind, row: &sqlx::postgres::PgRow, idx: usize) -> String {
    use sqlx::{Row, ValueRef};
    let cell = match row.try_get_raw(idx) {
        Ok(raw) if !raw.is_null() => match raw.as_str() {
            Ok(s) => RawCell::Text(s),
            Err(_) => match raw.as_bytes() {
                Ok(b) => RawCell::Bytes(b),
                Err(_) => RawCell::Null,
            },
        },
        _ => RawCell::Null,
    };
    literal(Dialect::Postgres, kind, cell)
}

/// SQLite 行的某一列 → 字面量（rusqlite 的值本身就是强类型的）。
pub fn sqlite_literal(value: rusqlite::types::ValueRef<'_>) -> String {
    use rusqlite::types::ValueRef;
    match value {
        ValueRef::Null => "NULL".to_string(),
        ValueRef::Integer(n) => n.to_string(),
        ValueRef::Real(f) => {
            if !f.is_finite() {
                // SQLite 没有字面的 Infinity：超出双精度范围的指数会被解析成 Inf。
                if f > 0.0 {
                    "9e999".to_string()
                } else {
                    "-9e999".to_string()
                }
            } else {
                let s = f.to_string();
                // 整数形式的实数补上 ".0"：写回没有 REAL 亲缘的列时仍是实数（sqlite3 .dump 同样处理）。
                if s.contains('.') || s.contains(['e', 'E']) {
                    s
                } else {
                    format!("{s}.0")
                }
            }
        }
        ValueRef::Text(t) => match std::str::from_utf8(t) {
            Ok(s) => quote_string(Dialect::Sqlite, s),
            Err(_) => hex_literal(Dialect::Sqlite, t),
        },
        ValueRef::Blob(b) => hex_literal(Dialect::Sqlite, b),
    }
}

// ===========================================================================
// 导出
// ===========================================================================

/// 导出请求（控制台与 MCP 共用）。
#[derive(Debug, Clone, Default)]
pub struct ExportSpec {
    /// 表模式：表名，可带限定名（MySQL `db.table`、PostgreSQL `schema.table`）。
    /// 与 [`ExportSpec::sql`] 二选一。
    pub table: Option<String>,
    /// 查询模式：一条只读查询，结果行写成 `INSERT INTO insert_into`。
    pub sql: Option<String>,
    /// 查询模式必填：INSERT 的目标表名（只取最后一段，不带库前缀——导入时落在
    /// 目标会话的当前库）。
    pub insert_into: Option<String>,
    /// 表模式可选：行过滤条件，可带或不带 `WHERE` 关键字（如
    /// `status = 1 AND created_at >= '2026-01-01'`）。
    pub filter: Option<String>,
    /// 表模式：附带 `DROP TABLE IF EXISTS` + 建表语句。
    pub with_ddl: bool,
    /// 导出数据行（INSERT）；`false` = 仅结构。
    pub with_data: bool,
}

/// 导出结果。
#[derive(Debug, Clone)]
pub struct ExportSummary {
    /// 导出对象的描述（如 ``表 `app`.`orders` ``），供提示与审计用。
    pub object: String,
    /// 写出的数据行数（仅结构时为 0）。
    pub rows: u64,
    /// 文件大小（字节）。
    pub bytes: u64,
    pub elapsed_ms: u64,
}

/// 解析并校验后的导出计划（纯函数产物，便于单测）。
#[derive(Debug, Clone)]
struct ExportPlan {
    /// 导出对象描述（写进文件头）。
    object: String,
    /// INSERT / DROP 语句里的表名（已引用，不带库前缀）。
    insert_target: String,
    /// 取建表语句的参数：表模式且 with_ddl 时为 `Some`。
    ddl: Option<DdlArgs>,
    /// 数据查询；仅结构时为 `None`。
    select: Option<String>,
}

/// 取建表语句的参数（各方言的 [`DbConnHandle::table_ddl`] 入参）。
#[derive(Debug, Clone)]
struct DdlArgs {
    /// MySQL 传库名（`SHOW CREATE TABLE \`db\`.\`t\``）；PG / SQLite 不用。
    database: Option<String>,
    /// MySQL / SQLite 传表名；PG 传 `schema.table`。
    table: String,
}

impl ExportPlan {
    fn build(dialect: Dialect, spec: &ExportSpec) -> AppResult<Self> {
        let (table, sql) = (nonempty(&spec.table), nonempty(&spec.sql));
        if !spec.with_ddl && !spec.with_data {
            return Err(AppError::InvalidInput(
                "withDdl 与 withData 至少要有一个为 true（否则导出内容为空）".into(),
            ));
        }
        match (table, sql) {
            (Some(_), Some(_)) => Err(AppError::InvalidInput(
                "table 与 sql 只能二选一：导出整张表用 table，导出查询结果用 sql".into(),
            )),
            (None, None) => Err(AppError::InvalidInput(
                "必须指定要导出的表（table）或查询（sql）".into(),
            )),
            (Some(table), None) => {
                let (prefix, name) = split_table_name(dialect, table)?;
                Ok(Self {
                    object: format!("表 {}", quote_qualified(dialect, prefix, name)),
                    insert_target: quote_raw(dialect, name),
                    ddl: spec.with_ddl.then(|| DdlArgs {
                        database: ddl_database(dialect, prefix),
                        table: ddl_table(dialect, prefix, name),
                    }),
                    select: spec.with_data.then(|| {
                        compose_table_select(dialect, prefix, name, nonempty(&spec.filter))
                    }),
                })
            }
            (None, Some(sql)) => {
                let insert_into = nonempty(&spec.insert_into).ok_or_else(|| {
                    AppError::InvalidInput(
                        "sql 模式必须指定 insertInto（INSERT 的目标表名）".into(),
                    )
                })?;
                let (_, name) = split_table_name(dialect, insert_into)?;
                Ok(Self {
                    object: format!("查询结果 → 表 {}", quote_raw(dialect, name)),
                    insert_target: quote_raw(dialect, name),
                    ddl: None,
                    select: Some(single_statement(sql, dialect)?),
                })
            }
        }
    }
}

/// 取出非空（去首尾空白后）的字符串字段。
fn nonempty(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// 标识符引用（不校验——调用方已校验，或名字来自结果集元数据）：内部同款引号加倍。
fn quote_raw(dialect: Dialect, ident: &str) -> String {
    let q = dialect.quote_char();
    format!("{q}{}{q}", ident.replace(q, &q.to_string().repeat(2)))
}

fn quote_qualified(dialect: Dialect, prefix: Option<&str>, name: &str) -> String {
    match prefix {
        Some(p) => format!("{}.{}", quote_raw(dialect, p), quote_raw(dialect, name)),
        None => quote_raw(dialect, name),
    }
}

/// 拆表名为 `(限定前缀, 表名)`，按方言校验每一段（防把表名拼进 SELECT / DDL
/// 时被注入）。MySQL / PostgreSQL 沿用各自的严格白名单，SQLite 走通用校验。
fn split_table_name<'a>(dialect: Dialect, table: &'a str) -> AppResult<(Option<&'a str>, &'a str)> {
    let parts: Vec<&str> = table.split('.').collect();
    if parts.len() > 2 || parts.iter().any(|p| p.is_empty()) {
        return Err(AppError::InvalidInput(format!(
            "非法表名 `{table}`（可带一个点作限定名，如 db.table）"
        )));
    }
    for p in &parts {
        match dialect {
            Dialect::MySql => {
                mysql::qualify_table_identifier(p).map_err(|_| {
                    AppError::InvalidInput(format!(
                        "非法表名 `{table}`（只允许字母、数字、下划线）"
                    ))
                })?;
            }
            Dialect::Postgres => {
                if !p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return Err(AppError::InvalidInput(format!("非法表名 `{table}`")));
                }
            }
            Dialect::Sqlite => super::validate_ident(p)?,
        }
    }
    Ok(if parts.len() == 2 {
        (Some(parts[0]), parts[1])
    } else {
        (None, parts[0])
    })
}

/// 取建表语句时的库参数：只有 MySQL 需要库名（PG 的 schema 在表名里，库由连接
/// 决定；SQLite 单文件）。
fn ddl_database(dialect: Dialect, prefix: Option<&str>) -> Option<String> {
    match dialect {
        Dialect::MySql => prefix.map(str::to_string),
        _ => None,
    }
}

/// 取建表语句时的表名参数。
fn ddl_table(dialect: Dialect, prefix: Option<&str>, name: &str) -> String {
    match (dialect, prefix) {
        (Dialect::Postgres, Some(p)) => format!("{p}.{name}"),
        _ => name.to_string(),
    }
}

/// 表模式的数据查询：`SELECT * FROM <表> [WHERE 过滤]`。过滤条件允许带 `WHERE`
/// 关键字，也允许 `ORDER BY` / `LIMIT` 等尾随子句。
fn compose_table_select(
    dialect: Dialect,
    prefix: Option<&str>,
    name: &str,
    filter: Option<&str>,
) -> String {
    let mut sql = format!("SELECT * FROM {}", quote_qualified(dialect, prefix, name));
    if let Some(f) = filter {
        let f = f.trim().trim_end_matches(';').trim_end();
        let rest = strip_keyword(f, "WHERE");
        if !rest.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(rest);
        }
    }
    sql
}

/// 去掉语句开头的某个关键字（大小写不敏感，须后跟空白或 `(`），没有则原样返回。
fn strip_keyword<'a>(sql: &'a str, keyword: &str) -> &'a str {
    let trimmed = sql.trim_start();
    if let Some(head) = trimmed.get(..keyword.len()) {
        if head.eq_ignore_ascii_case(keyword) {
            if let Some(after) = trimmed.get(keyword.len()..) {
                if after.is_empty() || after.starts_with(|c: char| c.is_whitespace() || c == '(') {
                    return after.trim_start();
                }
            }
        }
    }
    trimmed
}

/// 查询模式：调用方的 SQL 必须恰好是一条语句（可带结尾分号 / 前导注释）。
fn single_statement(sql: &str, dialect: Dialect) -> AppResult<String> {
    let fragments: Vec<&str> = top_level_fragments(sql, dialect.kind_name())
        .into_iter()
        .filter(|f| !strip_leading_comments(f).trim().is_empty())
        .collect();
    if fragments.len() != 1 {
        return Err(AppError::InvalidInput(format!(
            "sql 必须恰好是一条语句（当前切出 {} 条）",
            fragments.len()
        )));
    }
    Ok(fragments[0].trim().to_string())
}

/// 语句预览（前 200 字符，多出的以 … 标记）。
pub(crate) fn preview(sql: &str) -> String {
    let mut p: String = sql.chars().take(200).collect();
    if sql.chars().count() > 200 {
        p.push('…');
    }
    p
}

/// 把一条语句判成只读模式下的违规：返回给人看的原因；`None` = 只读放行。
///
/// 与控制台只读闸门同一套判定（`commands::db::enforce_read_only` 也走这里）：
/// 纯 `USE` 无副作用放行；查询形态的写副作用（`SELECT … INTO OUTFILE`、数据
/// 修改 CTE 等）先给出具体原因；其余按首关键字判定。
pub fn readonly_violation(stmt: &str) -> Option<String> {
    if mysql::parse_use_statement(stmt).is_some() {
        return None;
    }
    if let Some(reason) = crate::ai::tools::readonly_side_effect(stmt) {
        return Some(format!("只读模式不允许：{reason}"));
    }
    if let Some(reason) = crate::ai::tools::strict_readonly_side_effect(stmt) {
        return Some(format!("只读模式不允许：{reason}"));
    }
    if !crate::ai::tools::is_readonly_sql(stmt) {
        let kw = stmt.split_whitespace().next().unwrap_or("?");
        return Some(format!("只读模式不允许执行写操作（首关键字 {kw}）"));
    }
    None
}

/// 把表 / 查询导出为 SQL 文件。
///
/// - `source`：来源描述（连接名等），只写进文件头。
/// - `path`：本地路径；父目录必须存在，同名文件会被覆盖。导出中途失败（含取消）
///   会删除不完整的文件。
/// - `on_progress`：定期回调已写出的行数。
pub async fn export_to_file<F>(
    conn: &DbConnHandle,
    source: &str,
    spec: &ExportSpec,
    path: &str,
    cancel: &CancellationToken,
    mut on_progress: F,
) -> AppResult<ExportSummary>
where
    F: FnMut(u64),
{
    let dialect = Dialect::of(conn.kind());
    let plan = ExportPlan::build(dialect, spec)?;
    if let Some(select) = &plan.select {
        if let Some(reason) = readonly_violation(select) {
            return Err(AppError::InvalidInput(format!(
                "导出的查询必须是只读语句（{reason}）"
            )));
        }
    }
    // 建表语句先取：表不存在 / 无权限时在创建文件之前就报错，不留半截文件。
    let ddl_section = match &plan.ddl {
        Some(args) => Some(render_ddl_section(
            &fetch_ddl(conn, dialect, args).await?,
            &plan.insert_target,
        )),
        None => None,
    };

    let file = tokio::fs::File::create(path).await.map_err(|e| {
        AppError::InvalidInput(format!(
            "无法创建 SQL 文件 `{path}`（父目录不存在或没有写权限）：{e}"
        ))
    })?;
    let mut writer = tokio::io::BufWriter::with_capacity(FILE_BUF_BYTES, file);
    let started = Instant::now();
    let content = match (&plan.select, &ddl_section) {
        (Some(_), Some(_)) => "结构和数据",
        (Some(_), None) => "仅数据",
        _ => "仅结构",
    };
    let written = write_dump(
        &mut writer,
        conn,
        dialect,
        source,
        &plan,
        ddl_section.as_deref(),
        content,
        cancel,
        &mut on_progress,
    )
    .await;
    let written = match written {
        Ok(v) => match writer.flush().await {
            Ok(()) => Ok(v),
            Err(e) => Err(AppError::InvalidInput(format!(
                "写入 SQL 文件 `{path}` 失败：{e}"
            ))),
        },
        Err(e) => Err(e),
    };
    match written {
        Ok((bytes, rows)) => Ok(ExportSummary {
            object: plan.object.clone(),
            rows,
            bytes,
            elapsed_ms: started.elapsed().as_millis() as u64,
        }),
        Err(e) => {
            // 不完整的文件没有价值，还会被误当成可用备份：删掉（尽力而为）。
            drop(writer);
            let _ = tokio::fs::remove_file(path).await;
            Err(e)
        }
    }
}

/// 取建表语句并规范化（补结尾 `;\n`）。各方言在表不存在时返回的是以 `--` 开头
/// 的占位文本而不是错误，这里统一转成报错。
async fn fetch_ddl(conn: &DbConnHandle, dialect: Dialect, args: &DdlArgs) -> AppResult<String> {
    let raw = conn
        .table_ddl(args.database.as_deref(), &args.table)
        .await?;
    let t = raw.trim();
    if t.is_empty() || t.starts_with("--") {
        return Err(AppError::InvalidInput(format!(
            "无法获取 `{}` 的建表语句（表不存在或没有权限）",
            args.table
        )));
    }
    // PG 的近似 DDL 末尾带一行说明注释：分号要补在注释之前。
    let mut lines: Vec<&str> = t.lines().collect();
    if dialect == Dialect::Postgres {
        while lines
            .last()
            .map(|l| l.trim_start().starts_with("--"))
            .unwrap_or(false)
        {
            lines.pop();
        }
    }
    let mut ddl = lines
        .join("\n")
        .trim_end()
        .trim_end_matches(';')
        .trim_end()
        .to_string();
    ddl.push_str(";\n");
    Ok(ddl)
}

/// 表结构段：`DROP … IF EXISTS` + 建表语句。视图只能 `DROP VIEW`。
fn render_ddl_section(ddl: &str, insert_target: &str) -> String {
    let first_line = ddl.lines().next().unwrap_or("").to_ascii_uppercase();
    let drop = if first_line.contains("VIEW") {
        format!("DROP VIEW IF EXISTS {insert_target};\n")
    } else {
        format!("DROP TABLE IF EXISTS {insert_target};\n")
    };
    format!(
        "-- ----------------------------\n-- 表结构\n-- ----------------------------\n{drop}{ddl}"
    )
}

/// 文件头（全部是 `-- ` 注释行）。
fn file_header(source: &str, object: &str, content: &str) -> String {
    // 来源 / 对象描述压成单行：换行会把后续内容挤进注释。
    let one_line = |s: &str| s.replace(['\n', '\r'], " ");
    format!(
        "-- ------------------------------------------------------------\n\
         -- X-Term SQL 导出（{content}）\n\
         -- 来源: {source}\n\
         -- 对象: {object}\n\
         -- 时间: {ts}\n\
         -- ------------------------------------------------------------\n\n",
        source = one_line(source),
        object = one_line(object),
        ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
    )
}

/// 数据段之前的会话设置（导入方执行后生效）。
fn session_prelude(dialect: Dialect) -> &'static str {
    match dialect {
        // 与 mysqldump 一致：固定 SQL_MODE（去掉严格模式与 NO_BACKSLASH_ESCAPES——
        // 文件里的字符串字面量按反斜杠转义写出；放宽严格模式是为了零日期等历史
        // 数据能原样导入）、关闭外键检查；原值存进用户变量，文件末尾恢复。
        Dialect::MySql => {
            "-- 会话设置：导入时关闭外键检查、放宽 SQL_MODE（与 mysqldump 一致），文件末尾恢复\n\
             SET NAMES utf8mb4;\n\
             SET @XT_SQL_MODE = @@SESSION.SQL_MODE, SESSION SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO';\n\
             SET @XT_FK_CHECKS = @@SESSION.FOREIGN_KEY_CHECKS, SESSION FOREIGN_KEY_CHECKS = 0;\n"
        }
        Dialect::Postgres => {
            "-- 会话设置：文件为 UTF-8；字符串字面量按标准 SQL 转义（反斜杠不是转义符）\n\
             SET client_encoding = 'UTF8';\n\
             SET standard_conforming_strings = on;\n"
        }
        Dialect::Sqlite => {
            "-- 会话设置：导入时关闭外键检查，文件末尾恢复\n\
             PRAGMA foreign_keys = OFF;\n"
        }
    }
}

/// 数据段之后的会话恢复。
fn session_epilogue(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::MySql => {
            "SET SESSION SQL_MODE = @XT_SQL_MODE;\n\
             SET SESSION FOREIGN_KEY_CHECKS = @XT_FK_CHECKS;\n"
        }
        Dialect::Postgres => "",
        Dialect::Sqlite => "PRAGMA foreign_keys = ON;\n",
    }
}

/// 攒多行 INSERT：每攒满一批交出一条完整语句（含结尾 `;\n`）。
#[derive(Debug)]
struct InsertBatch {
    /// `INSERT INTO \`t\` (\`a\`, \`b\`) VALUES`。
    header: String,
    /// 当前语句的文本（已含 header）。
    pending: String,
    /// 当前语句已攒的行数。
    rows: usize,
}

impl InsertBatch {
    fn new(dialect: Dialect, insert_target: &str, columns: &[String]) -> Self {
        let header = format!(
            "INSERT INTO {} ({}) VALUES",
            insert_target,
            columns
                .iter()
                .map(|c| quote_raw(dialect, c))
                .collect::<Vec<_>>()
                .join(", ")
        );
        Self {
            header,
            pending: String::new(),
            rows: 0,
        }
    }

    /// 追加一行；需要另起一条语句时，返回攒好的上一条（含结尾分号与换行）。
    fn push(&mut self, literals: &[String]) -> Option<String> {
        let mut row = String::with_capacity(4);
        row.push('(');
        for (i, l) in literals.iter().enumerate() {
            if i > 0 {
                row.push_str(", ");
            }
            row.push_str(l);
        }
        row.push(')');

        let mut done = None;
        if self.rows > 0
            && (self.rows >= MAX_ROWS_PER_INSERT
                || self.pending.len() + row.len() + 2 > MAX_BYTES_PER_INSERT)
        {
            done = Some(self.take());
        }
        if self.rows == 0 {
            self.pending.push_str(&self.header);
            self.pending.push('\n');
        } else {
            self.pending.push_str(",\n");
        }
        self.pending.push_str(&row);
        self.rows += 1;
        done
    }

    /// 交出剩余行攒成的语句（没有则 `None`）。
    fn finish(&mut self) -> Option<String> {
        if self.rows > 0 {
            Some(self.take())
        } else {
            None
        }
    }

    fn take(&mut self) -> String {
        let mut s = std::mem::take(&mut self.pending);
        s.push_str(";\n");
        self.rows = 0;
        s
    }
}

/// 带字节计数的写入端。
struct Sink<'a, W> {
    writer: &'a mut tokio::io::BufWriter<W>,
    bytes: u64,
}

impl<W: AsyncWrite + Unpin> Sink<'_, W> {
    async fn put(&mut self, s: &str) -> AppResult<()> {
        self.writer
            .write_all(s.as_bytes())
            .await
            .map_err(|e| AppError::InvalidInput(format!("写入 SQL 文件失败：{e}")))?;
        self.bytes += s.len() as u64;
        Ok(())
    }
}

/// 写出整个文件：文件头 → 会话设置 → 表结构 → 数据（流式）→ 结尾。返回
/// `(字节数, 行数)`。
#[allow(clippy::too_many_arguments)]
async fn write_dump<W, F>(
    writer: &mut tokio::io::BufWriter<W>,
    conn: &DbConnHandle,
    dialect: Dialect,
    source: &str,
    plan: &ExportPlan,
    ddl_section: Option<&str>,
    content: &str,
    cancel: &CancellationToken,
    on_progress: &mut F,
) -> AppResult<(u64, u64)>
where
    W: AsyncWrite + Unpin,
    F: FnMut(u64),
{
    let mut sink = Sink { writer, bytes: 0 };
    sink.put(&file_header(source, &plan.object, content))
        .await?;
    let has_data = plan.select.is_some();
    if has_data {
        sink.put(session_prelude(dialect)).await?;
    }
    if let Some(section) = ddl_section {
        sink.put("\n").await?;
        sink.put(section).await?;
    }

    let mut rows: u64 = 0;
    if let Some(select) = &plan.select {
        sink.put(&format!(
            "\n-- ----------------------------\n-- 数据: {}\n-- ----------------------------\n",
            plan.object
        ))
        .await?;

        // 生产端（读库）在独立任务里跑，行经有界通道送到这里写文件。
        let (tx, mut rx) = mpsc::channel::<DumpMsg>(DUMP_CHANNEL_CAPACITY);
        let producer_conn = conn.clone();
        let select = select.clone();
        let current_db = conn.current_db();
        let producer = tokio::spawn(async move {
            producer_conn
                .dump_rows(&select, current_db.as_deref(), tx)
                .await
        });

        let mut batch: Option<InsertBatch> = None;
        let mut failure: Option<AppError> = None;
        let mut last_progress = Instant::now();
        loop {
            if cancel.is_cancelled() {
                failure = Some(AppError::InvalidInput("导出已取消".into()));
                break;
            }
            let msg = match tokio::time::timeout(CANCEL_POLL, rx.recv()).await {
                Ok(Some(msg)) => msg,
                Ok(None) => break,  // 生产端结束
                Err(_) => continue, // 到点没有新行：回头检查取消
            };
            match msg {
                DumpMsg::Columns(columns) => {
                    batch = Some(InsertBatch::new(dialect, &plan.insert_target, &columns))
                }
                DumpMsg::Row(literals) => {
                    if let Some(b) = batch.as_mut() {
                        if let Some(stmt) = b.push(&literals) {
                            sink.put(&stmt).await?;
                        }
                        rows += 1;
                    }
                    if last_progress.elapsed() >= PROGRESS_INTERVAL {
                        on_progress(rows);
                        last_progress = Instant::now();
                    }
                }
            }
        }
        // 写入端先放弃（出错 / 取消）时关掉接收端，生产端的下一次发送才会失败并
        // 停止读取。
        drop(rx);
        let produced = producer.await;
        if failure.is_none() {
            match produced {
                Ok(Ok(())) => {}
                Ok(Err(e)) => failure = Some(e),
                Err(e) => failure = Some(AppError::Storage(format!("导出任务异常结束：{e}"))),
            }
        }
        if let Some(e) = failure {
            return Err(e);
        }
        if let Some(b) = batch.as_mut() {
            if let Some(stmt) = b.finish() {
                sink.put(&stmt).await?;
            }
        }
        on_progress(rows);
    }

    sink.put(&format!("\n-- 导出结束：{rows} 行\n")).await?;
    if has_data {
        sink.put(session_epilogue(dialect)).await?;
    }
    Ok((sink.bytes, rows))
}

// ===========================================================================
// 执行（source）
// ===========================================================================

/// 方言层执行脚本的结果（不带语句文本，由调用方按下标回查）。
#[derive(Debug, Default)]
pub struct ScriptRun {
    /// 每条成功语句的影响行数（按执行顺序）。
    pub affected: Vec<u64>,
    /// 首条失败语句的下标与错误信息。
    pub failure: Option<(usize, String)>,
    pub cancelled: bool,
}

/// 一条语句执行失败的信息。
#[derive(Debug, Clone)]
pub struct SourceFailure {
    /// 语句下标（从 0 起）。
    pub index: usize,
    /// 语句在文件中的行号（1-based）。
    pub line: u32,
    /// 语句前 200 字符。
    pub preview: String,
    pub message: String,
}

/// source 的结果。**不会回滚**：失败或取消之前执行成功的语句已经生效。
#[derive(Debug, Clone)]
pub struct SourceOutcome {
    pub statement_count: usize,
    /// 执行成功的语句数。
    pub executed: usize,
    /// 执行成功的语句的影响行数合计。
    pub affected: u64,
    pub failure: Option<SourceFailure>,
    pub cancelled: bool,
}

impl SourceOutcome {
    /// 全部语句都执行成功。
    pub fn success(&self) -> bool {
        self.failure.is_none() && !self.cancelled
    }
}

/// 执行一个脚本（source）：在同一条独占连接上顺序执行、首错即停。`on_progress`
/// 每执行完一条语句回调 `(已完成条数, 累计影响行数)`。
pub async fn source<F>(
    conn: &DbConnHandle,
    stmts: &[ScriptStatement],
    cancel: &CancellationToken,
    mut on_progress: F,
) -> AppResult<SourceOutcome>
where
    F: FnMut(usize, u64),
{
    let run = conn
        .run_script(stmts, cancel, |done, affected| on_progress(done, affected))
        .await?;
    Ok(SourceOutcome {
        statement_count: stmts.len(),
        executed: run.affected.len(),
        affected: run.affected.iter().sum(),
        failure: run.failure.map(|(index, message)| {
            let stmt = &stmts[index];
            SourceFailure {
                index,
                line: stmt.line,
                preview: preview(&stmt.sql),
                message,
            }
        }),
        cancelled: run.cancelled,
    })
}

/// 脚本预检时的一条危险语句（`DROP` / `TRUNCATE` / 无 WHERE 的 `DELETE` 等）。
#[derive(Debug, Clone)]
pub struct ScriptDanger {
    pub line: u32,
    pub preview: String,
    pub reason: String,
}

/// 脚本预检结果（执行前给用户看）。
#[derive(Debug, Clone)]
pub struct ScriptCheck {
    pub statement_count: usize,
    /// 只读模式下第一条不被允许的语句（含行号与原因）；`None` = 全部放行。
    pub read_only_blocked: Option<String>,
    /// 危险语句（最多列出 [`MAX_DANGERS_LISTED`] 条）。
    pub dangers: Vec<ScriptDanger>,
    /// 危险语句总数。
    pub danger_count: usize,
}

/// 预检脚本：语句数、只读模式是否放行、有哪些危险语句。只做静态判定，不执行。
pub fn inspect_script(stmts: &[ScriptStatement]) -> ScriptCheck {
    let mut check = ScriptCheck {
        statement_count: stmts.len(),
        read_only_blocked: None,
        dangers: Vec::new(),
        danger_count: 0,
    };
    for s in stmts {
        if check.read_only_blocked.is_none() {
            if let Some(reason) = readonly_violation(&s.sql) {
                check.read_only_blocked = Some(format!("第 {} 行：{reason}", s.line));
            }
        }
        if let Some(reason) = crate::ai::tools::sql_confirm_reason(&s.sql) {
            check.danger_count += 1;
            if check.dangers.len() < MAX_DANGERS_LISTED {
                check.dangers.push(ScriptDanger {
                    line: s.line,
                    preview: preview(&s.sql),
                    reason,
                });
            }
        }
    }
    check
}

/// 读出的 SQL 文件。
#[derive(Debug, Clone)]
pub struct SqlFileText {
    pub text: String,
    pub size_bytes: u64,
}

/// 读取本地 SQL 文件（同步 IO，调用方放在阻塞线程池里）：必须是文件、不超过
/// [`MAX_SQL_FILE_BYTES`]、UTF-8 编码（允许带 BOM）。
pub fn read_sql_script(path: &str) -> AppResult<SqlFileText> {
    let p = Path::new(path);
    let io_err = |e: std::io::Error| {
        AppError::InvalidInput(format!(
            "无法读取 SQL 文件 `{path}`（不存在或没有读权限）：{e}"
        ))
    };
    let meta = std::fs::metadata(p).map_err(io_err)?;
    if !meta.is_file() {
        return Err(AppError::InvalidInput(format!("`{path}` 不是文件")));
    }
    if meta.len() > MAX_SQL_FILE_BYTES {
        return Err(AppError::InvalidInput(format!(
            "SQL 文件 `{path}` 超过大小上限 {} MB（{}）",
            MAX_SQL_FILE_BYTES / (1024 * 1024),
            human_bytes(meta.len())
        )));
    }
    let bytes = std::fs::read(p).map_err(io_err)?;
    let text = String::from_utf8(bytes).map_err(|_| {
        AppError::InvalidInput(format!(
            "SQL 文件 `{path}` 不是 UTF-8 编码：请先转成 UTF-8 再执行（不做猜测转码，避免导入乱码数据）"
        ))
    })?;
    Ok(SqlFileText {
        text: text.strip_prefix('\u{feff}').unwrap_or(&text).to_string(),
        size_bytes: meta.len(),
    })
}

/// 按方言把脚本切成语句（薄封装，见 [`split_sql_script`]）。
pub fn split_script(script: &str, kind: &str) -> Vec<ScriptStatement> {
    split_sql_script(script, kind)
}

/// 字节数的人读形式（`1.2 MB`）。
pub fn human_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    let b = bytes as f64;
    if bytes >= GB {
        format!("{:.2} GB", b / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", b / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", b / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// RAII 取消：持有者被丢弃（超时、服务停止、调用方放弃等待）时取消令牌。
/// SQLite 的脚本在阻塞线程池里跑，光丢掉 future 拦不住它继续执行后面的语句。
#[derive(Debug, Default)]
pub struct CancelOnDrop(pub CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn row(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    /// MySQL：按列类型分类——数值不加引号、NULL 保留、文本反斜杠转义、二进制
    /// 十六进制；TEXT 与 BLOB 同为字节串但分类不同。
    #[test]
    fn mysql_literals_follow_column_kind() {
        use ColKind::{Binary, Number, String};
        let d = Dialect::MySql;
        assert_eq!(mysql_col_kind("TEXT"), String);
        assert_eq!(mysql_col_kind("TINYTEXT"), String);
        assert_eq!(mysql_col_kind("BLOB"), Binary);
        assert_eq!(mysql_col_kind("LONGBLOB"), Binary);
        assert_eq!(mysql_col_kind("VARBINARY"), Binary);
        assert_eq!(mysql_col_kind("BIGINT UNSIGNED"), Number);
        assert_eq!(mysql_col_kind("BOOLEAN"), Number);
        assert_eq!(mysql_col_kind("DECIMAL"), Number);
        assert_eq!(mysql_col_kind("DATETIME"), String);
        assert_eq!(mysql_col_kind("JSON"), String);

        assert_eq!(literal(d, String, RawCell::Null), "NULL");
        assert_eq!(literal(d, String, RawCell::Text("a'b")), r"'a\'b'");
        assert_eq!(literal(d, String, RawCell::Text("a\\b")), r"'a\\b'");
        assert_eq!(
            literal(d, String, RawCell::Text("a\nb\0c\r\x1a")),
            r"'a\nb\0c\r\Z'"
        );
        assert_eq!(literal(d, String, RawCell::Text("中文")), "'中文'");
        assert_eq!(literal(d, Number, RawCell::Text("-12.50")), "-12.50");
        assert_eq!(literal(d, Number, RawCell::Text("1e-7")), "1e-7");
        // 数值列的文本不是干净数值（不该出现）：退回带引号的字符串，交给服务器转换。
        assert_eq!(literal(d, Number, RawCell::Text("12'x")), r"'12\'x'");
        assert_eq!(literal(d, Number, RawCell::Text("")), "''");
        assert_eq!(
            literal(d, Binary, RawCell::Bytes(&[0x52, 0x51, 0x0a, 0xff])),
            "0x52510aff"
        );
        // 二进制列恰是合法 UTF-8 也按字节写。
        assert_eq!(literal(d, Binary, RawCell::Text("abc")), "0x616263");
        assert_eq!(literal(d, Binary, RawCell::Null), "NULL");
    }

    /// PostgreSQL：只有数值不加引号，其余（含 BYTEA 的十六进制文本、NaN）按
    /// 标准 SQL 字符串写出；SQLite：BLOB 用 X'…'、实数补 .0。
    #[test]
    fn pg_and_sqlite_literals() {
        use ColKind::{Number, String};
        assert_eq!(pg_col_kind("INT8"), Number);
        assert_eq!(pg_col_kind("NUMERIC"), Number);
        assert_eq!(pg_col_kind("TEXT"), String);
        assert_eq!(pg_col_kind("BYTEA"), String);
        assert_eq!(pg_col_kind("INT4[]"), String);

        let pg = Dialect::Postgres;
        assert_eq!(literal(pg, String, RawCell::Text("it's")), "'it''s'");
        // 反斜杠是字面量（文件头已设 standard_conforming_strings = on）。
        assert_eq!(literal(pg, String, RawCell::Text("a\\b")), "'a\\b'");
        assert_eq!(
            literal(pg, String, RawCell::Text("\\x52510a")),
            "'\\x52510a'"
        );
        assert_eq!(literal(pg, String, RawCell::Text("NaN")), "'NaN'");
        assert_eq!(literal(pg, Number, RawCell::Text("-42")), "-42");
        assert_eq!(literal(pg, Number, RawCell::Text("Infinity")), "'Infinity'");
        assert_eq!(
            literal(pg, String, RawCell::Bytes(&[0x01, 0x02])),
            "'\\x0102'"
        );

        assert_eq!(sqlite_literal(rusqlite::types::ValueRef::Null), "NULL");
        assert_eq!(sqlite_literal(rusqlite::types::ValueRef::Integer(-7)), "-7");
        assert_eq!(sqlite_literal(rusqlite::types::ValueRef::Real(2.0)), "2.0");
        assert_eq!(sqlite_literal(rusqlite::types::ValueRef::Real(0.5)), "0.5");
        assert_eq!(
            sqlite_literal(rusqlite::types::ValueRef::Real(f64::INFINITY)),
            "9e999"
        );
        assert_eq!(
            sqlite_literal(rusqlite::types::ValueRef::Text(b"it's".as_slice())),
            "'it''s'"
        );
        assert_eq!(
            sqlite_literal(rusqlite::types::ValueRef::Blob(&[0xab, 0xcd][..])),
            "X'abcd'"
        );
    }

    /// 多行 INSERT：行数或字节数到上限就另起一条语句；超大行独占一条。
    #[test]
    fn insert_batch_splits_by_rows_and_bytes() {
        let cols = vec!["a".to_string(), "b".to_string()];
        let mut b = InsertBatch::new(Dialect::MySql, "`t`", &cols);
        assert!(b.finish().is_none(), "没有行时不产生语句");

        let mut done = Vec::new();
        for i in 0..(MAX_ROWS_PER_INSERT + 2) {
            if let Some(stmt) = b.push(&row(&[&i.to_string(), "'x'"])) {
                done.push(stmt);
            }
        }
        if let Some(stmt) = b.finish() {
            done.push(stmt);
        }
        assert_eq!(done.len(), 2);
        assert_eq!(
            done[0].lines().count(),
            MAX_ROWS_PER_INSERT + 1,
            "header + 500 行"
        );
        assert!(done[0].starts_with("INSERT INTO `t` (`a`, `b`) VALUES\n"));
        assert!(done[0].trim_end().ends_with(");"));
        assert!(done[1].contains("\n(500, 'x'),\n(501, 'x');"));

        // 字节上限：每行约 100 KB，几行就该另起一条。
        let big = format!("'{}'", "x".repeat(100 * 1024));
        let mut b = InsertBatch::new(Dialect::Postgres, "\"t\"", &cols);
        let mut done = Vec::new();
        for _ in 0..20 {
            if let Some(stmt) = b.push(&row(&["1", &big])) {
                done.push(stmt);
            }
        }
        done.extend(b.finish());
        assert_eq!(
            done.len(),
            4,
            "20 行 × 100 KB ≈ 2 MB，按 512 KB 上限切成 4 条"
        );
        for stmt in &done {
            assert!(
                stmt.len() <= MAX_BYTES_PER_INSERT + 1024,
                "单条语句不超上限：{}",
                stmt.len()
            );
        }

        // 单行自身超过上限：独占一条语句，不丢数据，前后的行各自成条。
        let huge = format!("'{}'", "y".repeat(MAX_BYTES_PER_INSERT + 10));
        let mut b = InsertBatch::new(Dialect::MySql, "`t`", &cols);
        let mut done = Vec::new();
        for v in ["'a'", &huge, "'b'"] {
            if let Some(stmt) = b.push(&row(&["1", v])) {
                done.push(stmt);
            }
        }
        done.extend(b.finish());
        assert_eq!(done.len(), 3);
        assert_eq!(done[0], "INSERT INTO `t` (`a`, `b`) VALUES\n(1, 'a');\n");
        assert_eq!(
            done[1],
            format!("INSERT INTO `t` (`a`, `b`) VALUES\n(1, {huge});\n")
        );
        assert_eq!(done[2], "INSERT INTO `t` (`a`, `b`) VALUES\n(1, 'b');\n");
    }

    /// 导出计划（表模式）：限定名分段引用；INSERT / DROP 目标不带库前缀；过滤
    /// 条件带不带 WHERE 都行；仅结构 / 仅数据的组合。
    #[test]
    fn export_plan_table_mode() {
        let spec = ExportSpec {
            table: Some("app.orders".into()),
            filter: Some("WHERE status = 1;".into()),
            with_ddl: true,
            with_data: true,
            ..Default::default()
        };
        let plan = ExportPlan::build(Dialect::MySql, &spec).unwrap();
        assert_eq!(plan.object, "表 `app`.`orders`");
        assert_eq!(plan.insert_target, "`orders`");
        assert_eq!(
            plan.select.as_deref(),
            Some("SELECT * FROM `app`.`orders` WHERE status = 1")
        );
        let ddl = plan.ddl.unwrap();
        assert_eq!(ddl.database.as_deref(), Some("app"));
        assert_eq!(ddl.table, "orders");

        // PG：schema 进表名参数，不传库。
        let plan = ExportPlan::build(
            Dialect::Postgres,
            &ExportSpec {
                table: Some("public.users".into()),
                with_ddl: true,
                with_data: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            plan.select.as_deref(),
            Some("SELECT * FROM \"public\".\"users\"")
        );
        assert_eq!(plan.insert_target, "\"users\"");
        let ddl = plan.ddl.unwrap();
        assert!(ddl.database.is_none());
        assert_eq!(ddl.table, "public.users");

        // 过滤条件不带 WHERE 关键字、允许尾随子句。
        let plan = ExportPlan::build(
            Dialect::MySql,
            &ExportSpec {
                table: Some("t".into()),
                filter: Some("  a > 1 ORDER BY id LIMIT 10  ".into()),
                with_ddl: false,
                with_data: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            plan.select.as_deref(),
            Some("SELECT * FROM `t` WHERE a > 1 ORDER BY id LIMIT 10")
        );
        assert!(plan.ddl.is_none());

        // 仅结构：没有数据查询。
        let plan = ExportPlan::build(
            Dialect::MySql,
            &ExportSpec {
                table: Some("t".into()),
                with_ddl: true,
                with_data: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(plan.select.is_none());
    }

    /// 导出计划（查询模式）与各种非法输入。
    #[test]
    fn export_plan_query_mode_and_rejections() {
        let base = ExportSpec {
            with_ddl: false,
            with_data: true,
            ..Default::default()
        };
        let plan = ExportPlan::build(
            Dialect::MySql,
            &ExportSpec {
                sql: Some("-- 备注\nSELECT id, name FROM t WHERE x = ';';\n".into()),
                insert_into: Some("dst.t_summary".into()),
                ..base.clone()
            },
        )
        .unwrap();
        assert_eq!(plan.insert_target, "`t_summary`");
        assert_eq!(plan.object, "查询结果 → 表 `t_summary`");
        assert!(plan
            .select
            .as_deref()
            .unwrap()
            .contains("SELECT id, name FROM t WHERE x = ';'"));
        assert!(plan.ddl.is_none());

        let err = |spec: &ExportSpec| {
            ExportPlan::build(Dialect::MySql, spec)
                .err()
                .unwrap()
                .to_string()
        };
        assert!(err(&base).contains("必须指定要导出的表"));
        assert!(err(&ExportSpec {
            table: Some("t".into()),
            sql: Some("SELECT 1".into()),
            with_data: true,
            ..Default::default()
        })
        .contains("只能二选一"));
        assert!(err(&ExportSpec {
            sql: Some("SELECT 1".into()),
            with_data: true,
            ..Default::default()
        })
        .contains("insertInto"));
        assert!(err(&ExportSpec {
            sql: Some("SELECT 1; SELECT 2".into()),
            insert_into: Some("t".into()),
            with_data: true,
            ..Default::default()
        })
        .contains("恰好是一条语句"));
        assert!(err(&ExportSpec {
            table: Some("t".into()),
            ..Default::default()
        })
        .contains("至少要有一个为 true"));
        // 表名 / 过滤里的注入片段被标识符白名单挡下。
        for bad in ["t; DROP TABLE x", "a.b.c", "t` OR 1=1 -- ", ".t", "t."] {
            let e = err(&ExportSpec {
                table: Some(bad.into()),
                with_data: true,
                ..Default::default()
            });
            assert!(e.contains("非法表名"), "`{bad}`: {e}");
        }
        // MySQL / PG 沿用严格白名单（与 DESCRIBE 等入口一致，不收中文表名）；
        // SQLite 走通用校验，中文表名照常导出。
        assert!(ExportPlan::build(
            Dialect::MySql,
            &ExportSpec {
                table: Some("订单".into()),
                with_data: true,
                ..Default::default()
            }
        )
        .is_err());
        assert!(ExportPlan::build(
            Dialect::Postgres,
            &ExportSpec {
                table: Some("订单".into()),
                with_data: true,
                ..Default::default()
            }
        )
        .is_err());
        let lite = ExportPlan::build(
            Dialect::Sqlite,
            &ExportSpec {
                table: Some("订单".into()),
                with_ddl: true,
                with_data: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(lite.select.as_deref(), Some("SELECT * FROM \"订单\""));
        assert_eq!(lite.insert_target, "\"订单\"");
        let e = err(&ExportSpec {
            sql: Some("SELECT 1".into()),
            insert_into: Some("bad-name; drop".into()),
            with_data: true,
            ..Default::default()
        });
        assert!(e.contains("非法表名"), "{e}");
    }

    /// 非只读的导出查询被拒：表模式的过滤条件拼进去之后整条复核，查询模式同理。
    #[test]
    fn export_rejects_non_readonly_queries() {
        assert!(readonly_violation("SELECT * FROM `t` WHERE 1 INTO OUTFILE '/tmp/x'").is_some());
        assert!(readonly_violation("SELECT 1 UNION SELECT 2").is_none());
        assert!(readonly_violation("SELECT * FROM t; DROP TABLE t").is_some());
        assert!(readonly_violation("USE app").is_none());
        assert!(readonly_violation("INSERT INTO t VALUES (1)")
            .unwrap()
            .contains("首关键字 INSERT"));
        assert!(readonly_violation(
            "WITH d AS (DELETE FROM users RETURNING *) SELECT count(*) FROM d"
        )
        .unwrap()
        .contains("只读模式不允许"));
    }

    /// 脚本预检：危险语句逐条列出（带行号），只读违例给出第一条的行号；注释、
    /// 空行、USE 都不算问题。
    #[test]
    fn inspect_script_flags_danger_and_readonly() {
        let script = "-- dump\nSET NAMES utf8mb4;\n\nDROP TABLE IF EXISTS `t`;\nCREATE TABLE `t` (id int);\nINSERT INTO `t` VALUES (1), (2);\nSELECT * FROM `t`;\n";
        let stmts = split_script(script, "mysql");
        assert_eq!(stmts.len(), 5);
        assert_eq!(stmts[0].line, 2);
        let check = inspect_script(&stmts);
        assert_eq!(check.statement_count, 5);
        // 只读模式与控制台同一规则：`SET` 也不放行（首条违例是文件头部的 SET NAMES）。
        assert!(
            check
                .read_only_blocked
                .as_deref()
                .unwrap()
                .contains("第 2 行"),
            "{:?}",
            check.read_only_blocked
        );
        assert!(
            check
                .read_only_blocked
                .as_deref()
                .unwrap()
                .contains("首关键字 SET"),
            "{:?}",
            check.read_only_blocked
        );
        assert_eq!(check.danger_count, 1);
        assert_eq!(check.dangers[0].line, 4);
        assert!(check.dangers[0].preview.starts_with("DROP TABLE"));
        assert_eq!(check.dangers[0].reason, "DROP 不可逆");

        let ok = split_script("SELECT 1;\nUSE app;\nSHOW TABLES;", "mysql");
        let check = inspect_script(&ok);
        assert!(check.read_only_blocked.is_none());
        assert!(check.dangers.is_empty());
        assert!(inspect_script(&[]).read_only_blocked.is_none());
    }

    /// 语句预览截到 200 字符。
    #[test]
    fn preview_truncates() {
        assert_eq!(preview("SELECT 1"), "SELECT 1");
        let long = "x".repeat(300);
        let p = preview(&long);
        assert_eq!(p.chars().count(), 201);
        assert!(p.ends_with('…'));
    }

    /// 文件头与会话设置必须全是合法的 `-- ` 注释行 + 可执行语句：切分器只能切出
    /// SET 语句，注释不能把后面的内容吃掉。
    #[test]
    fn header_and_session_statements_split_cleanly() {
        for d in [Dialect::MySql, Dialect::Postgres, Dialect::Sqlite] {
            let text = format!(
                "{}{}{}",
                file_header("源\n带换行", "表 `a`.`b`", "结构和数据"),
                session_prelude(d),
                session_epilogue(d)
            );
            for line in text.lines().take(6) {
                assert!(line.starts_with("-- "), "{line}");
            }
            let stmts = split_script(&text, d.kind_name());
            let sqls: Vec<&str> = stmts.iter().map(|s| s.sql.as_str()).collect();
            match d {
                Dialect::MySql => assert_eq!(sqls, ["SET NAMES utf8mb4", "SET @XT_SQL_MODE = @@SESSION.SQL_MODE, SESSION SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO'", "SET @XT_FK_CHECKS = @@SESSION.FOREIGN_KEY_CHECKS, SESSION FOREIGN_KEY_CHECKS = 0", "SET SESSION SQL_MODE = @XT_SQL_MODE", "SET SESSION FOREIGN_KEY_CHECKS = @XT_FK_CHECKS"]),
                Dialect::Postgres => assert_eq!(sqls, ["SET client_encoding = 'UTF8'", "SET standard_conforming_strings = on"]),
                Dialect::Sqlite => assert_eq!(sqls, ["PRAGMA foreign_keys = OFF", "PRAGMA foreign_keys = ON"]),
            }
            assert!(text.contains("来源: 源 带换行"), "来源里的换行要压成空格");
        }
    }

    /// 表结构段：表是 DROP TABLE，视图是 DROP VIEW；建表语句原样跟在后面。
    #[test]
    fn ddl_section_picks_drop_kind() {
        let s = render_ddl_section("CREATE TABLE `t` (\n  `id` int NOT NULL\n);\n", "`t`");
        assert!(s.starts_with("-- ----------------------------\n-- 表结构\n"));
        assert!(s.contains("DROP TABLE IF EXISTS `t`;\nCREATE TABLE `t` ("));
        let v = render_ddl_section("CREATE ALGORITHM=UNDEFINED VIEW `v` AS select 1;\n", "`v`");
        assert!(v.contains("DROP VIEW IF EXISTS `v`;"));
    }

    /// 读 SQL 文件：去掉 UTF-8 BOM；非 UTF-8 编码直接报错而不是猜编码。
    #[test]
    fn read_sql_script_strips_bom_and_rejects_non_utf8() {
        let dir = std::env::temp_dir().join(format!("xterm-sqlfile-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let p = dir.join("bom.sql");
        std::fs::write(&p, "\u{feff}SELECT 1;\n".as_bytes()).unwrap();
        let got = read_sql_script(p.to_str().unwrap()).unwrap();
        assert_eq!(got.text, "SELECT 1;\n");
        assert_eq!(got.size_bytes as usize, "\u{feff}SELECT 1;\n".len());

        let p = dir.join("gbk.sql");
        std::fs::write(
            &p,
            [
                0x53u8, 0x45, 0x4c, 0x45, 0x43, 0x54, 0x20, 0x27, 0xd6, 0xd0, 0x27,
            ],
        )
        .unwrap();
        let err = read_sql_script(p.to_str().unwrap())
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("UTF-8"), "{err}");

        let err = read_sql_script(dir.to_str().unwrap())
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("不是文件"), "{err}");
        let err = read_sql_script(dir.join("missing.sql").to_str().unwrap())
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("无法读取"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn human_bytes_formats() {
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(3 * 1024 * 1024), "3.00 MB");
        assert_eq!(human_bytes(1024 * 1024 * 1024), "1.00 GB");
    }

    /// 打开一个 SQLite 库作为导出 / source 的连接（引擎的 SQLite 方言分支）。
    fn open_sqlite(path: &Path) -> DbConnHandle {
        DbConnHandle::Sqlite(Arc::new(
            crate::database::SqliteConn::open(path.to_str().unwrap()).unwrap(),
        ))
    }

    /// 读出一个 SQLite 库里的行（强类型值：NULL 与空串、BLOB 都能区分），供比对。
    fn sqlite_rows(path: &Path, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
        let conn = rusqlite::Connection::open(path).unwrap();
        let mut stmt = conn.prepare(sql).unwrap();
        let n = stmt.column_count();
        let mut rows = stmt.query([]).unwrap();
        let mut out = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            let mut r = Vec::with_capacity(n);
            for i in 0..n {
                r.push(row.get::<_, rusqlite::types::Value>(i).unwrap());
            }
            out.push(r);
        }
        out
    }

    /// 端到端（SQLite 方言）：建表插数据 → export_to_file → read_sql_script + source
    /// 到另一个空库 → 逐值比对。覆盖控制台「导出 / 执行 SQL 文件」与 MCP 的
    /// export_sql / source_sql 共用的整条链路：文件头尾的会话语句、DROP / CREATE、
    /// 多行 INSERT、NULL 与空串、BLOB、引号 / 反斜杠 / 换行的转义。
    #[tokio::test]
    async fn sqlite_export_then_source_round_trips() {
        use rusqlite::types::Value;
        let dir = std::env::temp_dir().join(format!("xterm-sqlfile-e2e-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src_db, dst_db, dump) = (dir.join("src.db"), dir.join("dst.db"), dir.join("dump.sql"));
        let setup = rusqlite::Connection::open(&src_db).unwrap();
        setup
            .execute_batch(
                "CREATE TABLE items (
                    id INTEGER PRIMARY KEY,
                    name TEXT NOT NULL,
                    note TEXT,
                    price REAL,
                    data BLOB,
                    created TEXT
                );
                INSERT INTO items VALUES (1, 'it''s', '', 12.5, x'00ff10', '2026-12-02 10:00:00');
                INSERT INTO items VALUES (2, 'line1
line2', NULL, -0.25, NULL, NULL);
                INSERT INTO items VALUES (3, 'back\\slash', '中文', 1e30, x'', 'z');",
            )
            .unwrap();
        drop(setup);

        // 导出整张表（结构和数据）。
        let src = open_sqlite(&src_db);
        let cancel = CancellationToken::new();
        let mut progress_calls = 0;
        let spec = ExportSpec {
            table: Some("items".into()),
            with_ddl: true,
            with_data: true,
            ..Default::default()
        };
        let summary = export_to_file(
            &src,
            "测试库（sqlite）",
            &spec,
            dump.to_str().unwrap(),
            &cancel,
            |_| progress_calls += 1,
        )
        .await
        .unwrap();
        assert_eq!(summary.rows, 3);
        assert_eq!(summary.object, "表 \"items\"");
        assert!(progress_calls >= 1, "结束时应回调一次进度");
        let text = std::fs::read_to_string(&dump).unwrap();
        assert!(
            text.contains("DROP TABLE IF EXISTS \"items\";\nCREATE TABLE items ("),
            "{text}"
        );
        assert!(
            text.contains(
                "INSERT INTO \"items\" (\"id\", \"name\", \"note\", \"price\", \"data\", \"created\") VALUES\n"
            ),
            "{text}"
        );
        assert!(text.contains("X'00ff10'"), "{text}");
        assert!(text.contains("X''"), "空 BLOB 不能写成 NULL：{text}");
        assert!(text.contains("'it''s'"), "{text}");
        assert!(
            text.contains("PRAGMA foreign_keys = OFF;")
                && text.contains("PRAGMA foreign_keys = ON;"),
            "{text}"
        );
        assert!(text.contains("-- 导出结束：3 行"), "{text}");

        // source 到另一个空库，行数据逐值一致。
        let file = read_sql_script(dump.to_str().unwrap()).unwrap();
        let stmts = split_script(&file.text, "sqlite");
        let dst = open_sqlite(&dst_db);
        let mut last_done = 0;
        let outcome = source(&dst, &stmts, &cancel, |done, _| last_done = done)
            .await
            .unwrap();
        assert!(outcome.success(), "{:?}", outcome.failure);
        assert_eq!(outcome.executed, stmts.len());
        assert_eq!(last_done, stmts.len());
        let query = "SELECT id, name, note, price, data, created FROM items ORDER BY id";
        assert_eq!(sqlite_rows(&dst_db, query), sqlite_rows(&src_db, query));

        // 首错即停：第 3 条失败后第 4 条不再执行，前两条已生效（不回滚）。
        let script = "INSERT INTO items (id, name) VALUES (10, 'a');\n\
                      INSERT INTO items (id, name) VALUES (11, 'b');\n\
                      INSERT INTO no_such_table (x) VALUES (1);\n\
                      INSERT INTO items (id, name) VALUES (12, 'c');\n";
        let stmts = split_script(script, "sqlite");
        let outcome = source(&dst, &stmts, &cancel, |_, _| {}).await.unwrap();
        let failure = outcome.failure.as_ref().expect("第 3 条应失败");
        assert_eq!((failure.index, failure.line), (2, 3));
        assert!(
            failure.message.contains("no_such_table"),
            "{}",
            failure.message
        );
        assert_eq!(outcome.executed, 2);
        let ids: Vec<i64> = sqlite_rows(&dst_db, "SELECT id FROM items WHERE id >= 10 ORDER BY id")
            .into_iter()
            .map(|r| match &r[0] {
                Value::Integer(n) => *n,
                v => panic!("id 应为整数：{v:?}"),
            })
            .collect();
        assert_eq!(ids, [10, 11], "第 4 条不应执行，前两条应已生效");

        // 查询模式：只有 INSERT（目标表取 insertInto 的最后一段），没有建表语句。
        let q_dump = dir.join("query.sql");
        let spec = ExportSpec {
            sql: Some("SELECT id, name FROM items WHERE id <= 2 ORDER BY id".into()),
            insert_into: Some("main.copied".into()),
            with_ddl: false,
            with_data: true,
            ..Default::default()
        };
        let summary = export_to_file(&dst, "s", &spec, q_dump.to_str().unwrap(), &cancel, |_| {})
            .await
            .unwrap();
        assert_eq!(
            (summary.rows, summary.object.as_str()),
            (2, "查询结果 → 表 \"copied\"")
        );
        let text = std::fs::read_to_string(&q_dump).unwrap();
        assert!(
            text.contains("INSERT INTO \"copied\" (\"id\", \"name\") VALUES"),
            "{text}"
        );
        assert!(
            !text.contains("CREATE TABLE") && !text.contains("DROP TABLE"),
            "{text}"
        );

        // 非只读的导出查询被拒（在创建文件之前），不留文件。
        let bad_path = dir.join("bad.sql");
        let bad = ExportSpec {
            sql: Some("DELETE FROM items".into()),
            insert_into: Some("x".into()),
            with_data: true,
            ..Default::default()
        };
        let err = export_to_file(&dst, "s", &bad, bad_path.to_str().unwrap(), &cancel, |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("只读"), "{err}");
        assert!(!bad_path.exists());

        // 已取消的令牌：立即放弃，不完整的文件被删除。
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let err = export_to_file(
            &dst,
            "s",
            &spec,
            bad_path.to_str().unwrap(),
            &cancelled,
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("取消"), "{err}");
        assert!(!bad_path.exists());

        drop((src, dst));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
