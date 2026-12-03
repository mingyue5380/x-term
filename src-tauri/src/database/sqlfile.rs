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
//! - 本地路径不做沙箱（与 SSH MCP 的文件工具一致）：MCP 侧默认强制人工确认
//!   （「完全访问」运行模式除外），确认卡片显示完整本地路径。
//! - 导出的查询恒按只读校验（[`readonly_violation`]）。
//! - 文件大小上限 [`MAX_SQL_FILE_BYTES`]；编码只接受 UTF-8——不做猜测转码，
//!   避免 GBK / latin1 文件被当成 UTF-8 导入后静默写出乱码数据。

use std::collections::HashSet;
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
        // 空的二进制必须写成 x''：没有数字的 `0x` 在 MySQL 里不是字面量，会被当成
        // 列名（导入时报 Unknown column '0x'——2026-12 真实库集成测试发现）。
        Dialect::MySql if bytes.is_empty() => "x''".to_string(),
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
#[derive(Debug, Clone)]
pub struct ExportSpec {
    /// 单表模式：表名，可带限定名（MySQL `db.table`、PostgreSQL `schema.table`）。
    /// 与 [`ExportSpec::tables`]、[`ExportSpec::sql`] 三选一。
    pub table: Option<String>,
    /// 多表 / 整库模式：一次导出多张表（及视图）到同一个 SQL 文件，每项可带限定名。
    /// 与 [`ExportSpec::table`]、[`ExportSpec::sql`] 三选一；不支持 `filter`。
    pub tables: Option<Vec<String>>,
    /// 查询模式：一条只读查询，结果行写成 `INSERT INTO insert_into`。
    pub sql: Option<String>,
    /// 查询模式必填：INSERT 的目标表名（只取最后一段，不带库前缀——导入时落在
    /// 目标会话的当前库）。
    pub insert_into: Option<String>,
    /// 单表模式可选：行过滤条件，可带或不带 `WHERE` 关键字（如
    /// `status = 1 AND created_at >= '2026-01-01'`）。
    pub filter: Option<String>,
    /// 表模式：附带建表语句（是否先写 `DROP … IF EXISTS` 由 [`ExportSpec::drop_table`] 控制）。
    pub with_ddl: bool,
    /// 表模式且 [`ExportSpec::with_ddl`] 为真时：在建表前写入 `DROP TABLE/VIEW IF EXISTS`。
    /// 默认 `true`；设为 `false` 时不写 DROP，导入到已有同名表的库时会报错而不覆盖旧表。
    pub drop_table: bool,
    /// 导出数据行（INSERT）；`false` = 仅结构。
    pub with_data: bool,
}

impl Default for ExportSpec {
    fn default() -> Self {
        Self {
            table: None,
            tables: None,
            sql: None,
            insert_into: None,
            filter: None,
            with_ddl: false,
            drop_table: true,
            with_data: false,
        }
    }
}

/// 导出结果。
#[derive(Debug, Clone)]
pub struct ExportSummary {
    /// 导出对象的描述（如 ``表 `app`.`orders` `` 或 ``5 张表（…）``），供提示与审计用。
    pub object: String,
    /// 写出的数据行数（仅结构时为 0）。
    pub rows: u64,
    /// 文件大小（字节）。
    pub bytes: u64,
    pub elapsed_ms: u64,
}

/// 单张表（或查询）的导出单元。
#[derive(Debug, Clone)]
struct ExportItem {
    /// 单元对象描述（写进小节注释；单表时与 `ExportPlan::object` 相同）。
    object: String,
    /// INSERT / DROP 语句里的表名（已引用；MySQL 去掉库前缀，PG 仅保留非 `public` schema）。
    insert_target: String,
    /// 表模式的表（已引用的限定名，取数据 / 序列拨到最大值时用）；查询模式为空串。
    table_ref: String,
    /// 供 `list_views` 与视图依赖排序比对用的归一化标识（MySQL 不带库前缀，PG 带 schema）。
    view_match_key: String,
    /// 不带前缀的小写表/视图名（视图依赖排序与 MySQL 精确视图比对用）。
    short_name_lower: String,
    /// PG 自定义 schema（非 `public`）的已引用名，用于含 DDL 导出时写 `CREATE SCHEMA IF NOT EXISTS`。
    pg_custom_schema: Option<String>,
    /// MySQL 传限定库名时记录，供多表仅数据模式查视图。
    ddl_db: Option<String>,
    /// 取建表语句的参数：表模式且 with_ddl 时为 `Some`。
    ddl: Option<DdlArgs>,
    /// 数据查询；仅结构时为 `None`。
    select: Option<String>,
}

/// 解析并校验后的导出计划（纯函数产物，便于单测）。
#[derive(Debug, Clone)]
struct ExportPlan {
    /// 导出对象描述（写进文件头与 `ExportSummary.object`）。
    object: String,
    /// 建表前是否写入 `DROP … IF EXISTS`。
    drop_table: bool,
    /// 是否含建表语句。
    with_ddl: bool,
    /// 是否多表模式（`spec.tables` 传入）。
    multi: bool,
    /// 所有待导出单元（单表 / 查询时长度为 1；多表时为 ≥ 1）。
    items: Vec<ExportItem>,
}

/// 取建表语句的参数（各方言的 [`DbConnHandle::table_ddl`] 入参）。
#[derive(Debug, Clone)]
struct DdlArgs {
    /// MySQL 传库名（`SHOW CREATE TABLE \`db\`.\`t\``）；PG / SQLite 不用。
    database: Option<String>,
    /// MySQL / SQLite 传表名；PG 传 `schema.table`。
    table: String,
}

/// 构造单个表的导出单元（单表与多表模式共用）。
fn build_table_item(
    dialect: Dialect,
    table: &str,
    filter: Option<&str>,
    with_ddl: bool,
    with_data: bool,
) -> AppResult<ExportItem> {
    let (prefix, name) = split_table_name(dialect, table)?;
    let select = match with_data {
        true => Some(compose_table_select(dialect, prefix, name, filter)?),
        false => None,
    };
    // INSERT / DROP 目标名：
    // - MySQL 的前缀是数据库名，导出到其它库时不能带源库前缀；
    // - PG 的前缀是 schema：public 省略（兼容单表默认行为），非 public schema 保留，
    //   避免跨 schema 同名表互相覆盖或导入时找不到表。
    let insert_target = match (dialect, prefix) {
        (Dialect::Postgres, Some(p)) if !p.eq_ignore_ascii_case("public") => {
            quote_qualified(dialect, Some(p), name)
        }
        _ => quote_raw(dialect, name),
    };
    let ddl_db = ddl_database(dialect, prefix);
    let short_name_lower = name.to_ascii_lowercase();
    let view_match_key = match (dialect, prefix) {
        (Dialect::Postgres, Some(p)) => format!("{p}.{name}").to_ascii_lowercase(),
        _ => short_name_lower.clone(),
    };
    let pg_custom_schema = match (dialect, prefix) {
        (Dialect::Postgres, Some(p)) if !p.eq_ignore_ascii_case("public") => {
            Some(quote_raw(dialect, p))
        }
        _ => None,
    };
    Ok(ExportItem {
        object: format!("表 {}", quote_qualified(dialect, prefix, name)),
        insert_target,
        table_ref: quote_qualified(dialect, prefix, name),
        view_match_key,
        short_name_lower,
        pg_custom_schema,
        ddl_db: ddl_db.clone(),
        ddl: with_ddl.then(|| DdlArgs {
            database: ddl_db,
            table: ddl_table(dialect, prefix, name),
        }),
        select,
    })
}

impl ExportPlan {
    fn build(dialect: Dialect, spec: &ExportSpec) -> AppResult<Self> {
        let table = nonempty(&spec.table);
        let sql = nonempty(&spec.sql);
        let tables_opt: Option<Vec<&str>> = spec.tables.as_ref().map(|list| {
            let mut out: Vec<&str> = Vec::with_capacity(list.len());
            for item in list {
                let t = item.trim();
                if !t.is_empty() && !out.contains(&t) {
                    out.push(t);
                }
            }
            out
        });
        let has_tables = tables_opt.is_some();

        if !spec.with_ddl && !spec.with_data {
            return Err(AppError::InvalidInput(
                "withDdl 与 withData 至少要有一个为 true（否则导出内容为空）".into(),
            ));
        }

        let mode_count = usize::from(table.is_some())
            + usize::from(has_tables)
            + usize::from(sql.is_some());
        if mode_count > 1 {
            return Err(AppError::InvalidInput(
                "table、tables 与 sql 只能选其一：导出单表用 table，多表用 tables，查询结果用 sql"
                    .into(),
            ));
        }
        if mode_count == 0 {
            return Err(AppError::InvalidInput(
                "必须指定要导出的表（table / tables）或查询（sql）".into(),
            ));
        }

        if let Some(table) = table {
            let item = build_table_item(
                dialect,
                table,
                nonempty(&spec.filter),
                spec.with_ddl,
                spec.with_data,
            )?;
            return Ok(Self {
                object: item.object.clone(),
                drop_table: spec.drop_table,
                with_ddl: spec.with_ddl,
                multi: false,
                items: vec![item],
            });
        }

        if let Some(tables) = tables_opt {
            if tables.is_empty() {
                return Err(AppError::InvalidInput(
                    "tables 不能为空：至少需要指定一张表".into(),
                ));
            }
            if nonempty(&spec.filter).is_some() {
                return Err(AppError::InvalidInput(
                    "多表导出不支持过滤条件（where），单表导出才支持".into(),
                ));
            }
            let mut items = Vec::with_capacity(tables.len());
            for t in &tables {
                items.push(build_table_item(
                    dialect,
                    t,
                    None,
                    spec.with_ddl,
                    spec.with_data,
                )?);
            }
            let object = if items.len() == 1 {
                items[0].object.clone()
            } else {
                let preview: String = items
                    .iter()
                    .take(3)
                    .map(|it| it.table_ref.as_str())
                    .collect::<Vec<_>>()
                    .join("、");
                let suffix = if items.len() > 3 { " 等" } else { "" };
                format!("{} 张表（{preview}{suffix}）", items.len())
            };
            return Ok(Self {
                object,
                drop_table: spec.drop_table,
                with_ddl: spec.with_ddl,
                multi: true,
                items,
            });
        }

        let sql = sql.expect("mode_count == 1 已保证非空");
        let insert_into = nonempty(&spec.insert_into).ok_or_else(|| {
            AppError::InvalidInput("sql 模式必须指定 insertInto（INSERT 的目标表名）".into())
        })?;
        let (_, name) = split_table_name(dialect, insert_into)?;
        let insert_target = quote_raw(dialect, name);
        let object = format!("查询结果 → 表 {insert_target}");
        Ok(Self {
            object: object.clone(),
            drop_table: false,
            with_ddl: false,
            multi: false,
            items: vec![ExportItem {
                object,
                insert_target,
                table_ref: String::new(),
                view_match_key: String::new(),
                short_name_lower: String::new(),
                pg_custom_schema: None,
                ddl_db: None,
                ddl: None,
                select: Some(single_statement(sql, dialect)?),
            }],
        })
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
///
/// 拼好之后必须仍然是**一条**语句：过滤条件是从调用方原样拼进来的，`1; SELECT 2`
/// 这种多条全是查询的写法能过只读校验，但 PostgreSQL 的简单查询协议会真的返回多个
/// 结果集——导出只能处理一个。
fn compose_table_select(
    dialect: Dialect,
    prefix: Option<&str>,
    name: &str,
    filter: Option<&str>,
) -> AppResult<String> {
    let mut sql = format!("SELECT * FROM {}", quote_qualified(dialect, prefix, name));
    if let Some(f) = filter {
        let f = f.trim().trim_end_matches(';').trim_end();
        let rest = strip_keyword(f, "WHERE");
        if !rest.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(rest);
        }
    }
    // 不套用 single_statement（它会把注释剥掉、返回修剪后的片段）：这里只需要判定条数，
    // 语句文本原样执行。
    let fragments: Vec<&str> = top_level_fragments(&sql, dialect.kind_name())
        .into_iter()
        .filter(|f| !strip_leading_comments(f).trim().is_empty())
        .collect();
    if fragments.len() != 1 {
        return Err(AppError::InvalidInput(
            "过滤条件（where）里不能再写语句：只能是一段条件，例如 \"status = 1 AND id > 100\""
                .into(),
        ));
    }
    Ok(sql)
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

/// 按方言把一段 SQL 文本切分后逐条检查只读性：只要任意一条语句违规就返回原因。
///
/// 用于 DB MCP 多会话单连接只读守卫：直接调 [`readonly_violation`] 只看首条语句，
/// 挡不住 `SELECT 1; DROP TABLE users` 这种多语句拼接；这里先按方言切分再逐条判定，
/// 确保与只读 `source` 同等严密。空输入或纯注释返回 `None`（交由下游空 SQL 校验处理）。
pub fn sql_readonly_violation(sql: &str, kind: &str) -> Option<String> {
    let stmts = split_sql_script(sql, kind);
    for s in &stmts {
        if let Some(reason) = readonly_violation(&s.sql) {
            return Some(reason);
        }
    }
    None
}

/// 已完成前置元数据准备（DDL 拉取 / 视图分类）的单个导出单元。
struct PreparedItem {
    item: ExportItem,
    ddl: Option<DdlText>,
    is_view: bool,
}

/// 把表（单表或多表） / 查询导出为 SQL 文件。
///
/// - `source`：来源描述（连接名等），只写进文件头。
/// - `path`：本地路径；父目录必须存在，同名文件会被覆盖。导出中途失败（含取消）
///   会删除不完整的文件。
/// - `on_progress`：定期回调累计写出的行数。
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
    let mut plan = ExportPlan::build(dialect, spec)?;
    for item in &plan.items {
        if let Some(select) = &item.select {
            if let Some(reason) = readonly_violation(select) {
                return Err(AppError::InvalidInput(format!(
                    "导出的查询必须是只读语句（{reason}）"
                )));
            }
        }
    }

    // 建表语句先取：表不存在 / 无权限时在创建文件之前就报错，不留半截文件。
    // 多表模式下自动将普通表排在视图前面（确保视图依赖的表先建好）；
    // 多表「仅数据」模式自动跳过视图（避免生成 `INSERT INTO <视图>`）。
    let mut prepared: Vec<PreparedItem> = Vec::with_capacity(plan.items.len());
    let mut skipped_views: Vec<String> = Vec::new();

    if plan.with_ddl {
        let mut regular = Vec::with_capacity(plan.items.len());
        let mut views = Vec::new();
        for mut item in plan.items.drain(..) {
            if cancel.is_cancelled() {
                return Err(AppError::InvalidInput("导出已取消".into()));
            }
            let fetched = match &item.ddl {
                Some(args) => Some(fetch_ddl(conn, dialect, args).await?),
                None => None,
            };
            let is_view = fetched.as_ref().map(|f| f.is_view).unwrap_or(false);
            if is_view {
                // 视图只有定义可导：把视图的查询结果写成 INSERT INTO <视图名> 导不回
                // 去，也没有意义。对象描述里的「表」改成「视图」。
                item.select = None;
                item.object = item.object.replacen("表 ", "视图 ", 1);
                if !plan.multi {
                    plan.object = item.object.clone();
                }
                views.push(PreparedItem {
                    item,
                    ddl: fetched,
                    is_view: true,
                });
            } else {
                regular.push(PreparedItem {
                    item,
                    ddl: fetched,
                    is_view: false,
                });
            }
        }
        prepared.extend(regular);
        prepared.extend(sort_views_by_dependency(views));
    } else if plan.multi {
        // 多表仅数据模式：先拉视图清单精准跳过视图（不跨库 / 不跨 schema 误伤同名普通表）。
        let view_set = collect_view_keys(conn, dialect, &plan.items).await;
        for item in plan.items.drain(..) {
            if is_item_a_view(dialect, &item, &view_set) {
                skipped_views.push(item.table_ref.clone());
            } else {
                prepared.push(PreparedItem {
                    item,
                    ddl: None,
                    is_view: false,
                });
            }
        }
        if prepared.is_empty() {
            return Err(AppError::InvalidInput(
                "选中的对象全部是视图，仅数据模式无可导出内容".into(),
            ));
        }
    } else {
        for item in plan.items.drain(..) {
            prepared.push(PreparedItem {
                item,
                ddl: None,
                is_view: false,
            });
        }
    }

    let file = tokio::fs::File::create(path).await.map_err(|e| {
        AppError::InvalidInput(format!(
            "无法创建 SQL 文件 `{path}`（父目录不存在或没有写权限）：{e}"
        ))
    })?;
    let mut writer = tokio::io::BufWriter::with_capacity(FILE_BUF_BYTES, file);
    let started = Instant::now();
    let all_views = !prepared.is_empty() && prepared.iter().all(|p| p.is_view);
    let any_data = prepared.iter().any(|p| p.item.select.is_some());
    let any_ddl = prepared.iter().any(|p| p.ddl.is_some());
    let content = if all_views {
        "视图定义"
    } else {
        match (any_data, any_ddl) {
            (true, true) => "结构和数据",
            (true, false) => "仅数据",
            _ => "仅结构",
        }
    };
    let written = write_dump(
        &mut writer,
        conn,
        dialect,
        source,
        &plan,
        &prepared,
        &skipped_views,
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
            remove_file_best_effort(path).await;
            Err(e)
        }
    }
}

/// 收集待导出表所在库里的全部视图键（归一化）；查询失败时返回空集合不阻断导出。
///
/// 键格式：
/// - MySQL：`(Option<db_lower>, view_lower)`（带库名区分，避免跨库同名普通表被误当视图）；
/// - PostgreSQL：`(None, "schema.view")`（完整 schema 限定，绝不跨 schema 误判）；
/// - SQLite：`(None, view_lower)`。
async fn collect_view_keys(
    conn: &DbConnHandle,
    dialect: Dialect,
    items: &[ExportItem],
) -> HashSet<(Option<String>, String)> {
    let mut out = HashSet::new();
    match dialect {
        Dialect::MySql => {
            let mut dbs: Vec<Option<&str>> = Vec::new();
            for it in items {
                let db = it.ddl_db.as_deref();
                if !dbs.contains(&db) {
                    dbs.push(db);
                }
            }
            for db in dbs {
                if let Ok(vs) = conn.list_views(db).await {
                    let db_key = db.map(str::to_ascii_lowercase);
                    for v in vs {
                        out.insert((db_key.clone(), v.to_ascii_lowercase()));
                    }
                }
            }
        }
        Dialect::Postgres | Dialect::Sqlite => {
            if let Ok(vs) = conn.list_views(None).await {
                for v in vs {
                    out.insert((None, v.to_ascii_lowercase()));
                }
            }
        }
    }
    out
}

/// 精确判定一个待导出单元是否命中视图清单（纯函数，便于单测）。
fn is_item_a_view(
    dialect: Dialect,
    item: &ExportItem,
    view_set: &HashSet<(Option<String>, String)>,
) -> bool {
    match dialect {
        Dialect::MySql => {
            let db_key = item.ddl_db.as_deref().map(str::to_ascii_lowercase);
            view_set.contains(&(db_key, item.short_name_lower.clone()))
        }
        Dialect::Postgres => {
            let key = &item.view_match_key;
            if key.contains('.') {
                view_set.contains(&(None, key.clone()))
            } else {
                view_set.contains(&(None, format!("public.{key}")))
                    || view_set.contains(&(None, key.clone()))
            }
        }
        Dialect::Sqlite => view_set.contains(&(None, item.short_name_lower.clone())),
    }
}

/// 提取视图 `CREATE … VIEW … AS <body>` 的定义体（大小写折叠后供依赖匹配）。
fn view_body_lower(ddl: &str) -> String {
    let lower = ddl.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i] == b'a' && bytes[i + 1] == b's' {
            let before_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
            let after_ok = i + 2 >= bytes.len() || bytes[i + 2].is_ascii_whitespace();
            if before_ok && after_ok {
                return lower[i + 2..].to_string();
            }
        }
    }
    lower
}

/// 检查 SQL 文本（已转小写）是否按标识符边界提及 `ident`（已转小写，避免 `v1` 误命中 `v10`）。
fn sql_body_mentions_ident(body_lower: &str, ident_lower: &str) -> bool {
    if ident_lower.is_empty() {
        return false;
    }
    let bytes = body_lower.as_bytes();
    let mut start = 0;
    while let Some(pos) = body_lower[start..].find(ident_lower) {
        let abs = start + pos;
        let end = abs + ident_lower.len();
        let left_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let right_ok = end >= bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// 对视图列表做稳定拓扑排序：被依赖的视图排在前面（确保 `CREATE VIEW a AS SELECT * FROM z`
/// 时先建 `z` 再建 `a`）；无依赖时严格保持原有顺序，存在环时按原序兜底不死循环。
fn sort_views_by_dependency(views: Vec<PreparedItem>) -> Vec<PreparedItem> {
    let n = views.len();
    if n <= 1 {
        return views;
    }
    let bodies: Vec<String> = views
        .iter()
        .map(|v| {
            v.ddl
                .as_ref()
                // 去掉标识符引号，兼容 `"app"."z_base"` / `` `z_base` `` 与无引号写法。
                .map(|d| view_body_lower(&d.ddl).replace(['"', '`'], ""))
                .unwrap_or_default()
        })
        .collect();
    let schemas: Vec<Option<&str>> = views
        .iter()
        .map(|v| {
            v.item
                .view_match_key
                .split_once('.')
                .map(|(s, _)| s)
        })
        .collect();

    // adj[j] 包含依赖 j 的所有视图 i（j 须排在 i 之前）。
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut indeg: Vec<usize> = vec![0; n];
    for i in 0..n {
        for j in 0..n {
            if i == j {
                continue;
            }
            let same_or_default_schema = schemas[j].is_none()
                || schemas[j] == Some("public")
                || schemas[i] == schemas[j];
            let matched = sql_body_mentions_ident(&bodies[i], &views[j].item.view_match_key)
                || (same_or_default_schema
                    && sql_body_mentions_ident(&bodies[i], &views[j].item.short_name_lower));
            if matched {
                adj[j].push(i);
                indeg[i] += 1;
            }
        }
    }

    // 稳定 Kahn 算法：每步选入度为 0 且原下标最小的节点。
    let mut visited = vec![false; n];
    let mut order = Vec::with_capacity(n);
    while order.len() < n {
        let next = (0..n).find(|&idx| !visited[idx] && indeg[idx] == 0);
        let Some(u) = next else {
            // 出现环：剩余节点按原序补齐。
            for idx in 0..n {
                if !visited[idx] {
                    order.push(idx);
                }
            }
            break;
        };
        visited[u] = true;
        order.push(u);
        for &v in &adj[u] {
            indeg[v] = indeg[v].saturating_sub(1);
        }
    }

    let mut slots: Vec<Option<PreparedItem>> = views.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|idx| slots[idx].take())
        .collect()
}

/// 尽力删除文件。Windows 上句柄可能还在后台关闭，第一次会报「文件被占用」，
/// 所以带几次短间隔的重试；文件本来就不存在时直接返回。
async fn remove_file_best_effort(path: &str) {
    for attempt in 0..5 {
        match tokio::fs::remove_file(path).await {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            // 最后一次仍失败：没有别的办法了，留着（调用方的错误信息里已说明导出失败）。
            Err(_) if attempt == 4 => {
                log::warn!("[sqlfile] 删除不完整的导出文件失败: {path}");
                return;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

/// 取到的建表信息：规范化后的建表语句 + 序列 / 后置索引与注释 / 外键（PG）+ 是否是视图。
struct DdlText {
    ddl: String,
    sequences: Vec<super::DdlSequence>,
    /// PG 独立索引与表/列注释（建表或数据导入后写出）。
    post_ddl: Vec<String>,
    /// PG 外键约束（所有表的数据导入完成后统一添加）。
    foreign_keys: Vec<super::DdlForeignKey>,
    /// 视图 / 物化视图：只导定义，不导数据。
    is_view: bool,
}

/// 建表语句的第一行里有没有 VIEW（`CREATE VIEW` / `CREATE MATERIALIZED VIEW` /
/// MySQL 的 `CREATE ALGORITHM=… VIEW`）。
fn ddl_is_view(ddl: &str) -> bool {
    ddl.lines()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase()
        .contains("VIEW")
}

/// 按 DDL 第一行生成对应的 `DROP … IF EXISTS` 语句（含换行）。
fn drop_stmt_for_ddl(ddl: &str, insert_target: &str) -> String {
    let first_line = ddl.lines().next().unwrap_or("").to_ascii_uppercase();
    if first_line.contains("MATERIALIZED VIEW") {
        format!("DROP MATERIALIZED VIEW IF EXISTS {insert_target};\n")
    } else if first_line.contains("VIEW") {
        format!("DROP VIEW IF EXISTS {insert_target};\n")
    } else {
        format!("DROP TABLE IF EXISTS {insert_target};\n")
    }
}

/// 取建表语句并规范化（补结尾 `;\n`）。各方言在表不存在时返回的是以 `--` 开头
/// 的占位文本而不是错误，这里统一转成报错。
async fn fetch_ddl(conn: &DbConnHandle, dialect: Dialect, args: &DdlArgs) -> AppResult<DdlText> {
    let parts = conn
        .table_ddl_parts(args.database.as_deref(), &args.table)
        .await?;
    let t = parts.ddl.trim();
    if t.is_empty() || t.starts_with("--") {
        return Err(AppError::InvalidInput(format!(
            "无法获取 `{}` 的建表语句（表不存在或没有权限）",
            args.table
        )));
    }
    // PG 的 DDL 末尾若带说明注释：分号要补在注释之前。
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
    if dialect == Dialect::MySql {
        ddl = strip_mysql_definer(&ddl);
    }
    ddl.push_str(";\n");
    Ok(DdlText {
        is_view: ddl_is_view(&ddl),
        ddl,
        sequences: parts.sequences,
        post_ddl: parts.post_ddl,
        foreign_keys: parts.foreign_keys,
    })
}

/// 去掉 MySQL 视图定义里的 `DEFINER=`user`@`host``。
///
/// `SHOW CREATE TABLE` 对视图会给 `CREATE ALGORITHM=… DEFINER=`root`@`localhost`
/// SQL SECURITY DEFINER VIEW …`：留着的话，没有 SUPER 权限的账号导入时直接失败，
/// 视图也归导出库的账号所有。去掉后归执行导入的账号（与 mysqldump `--definer`
/// 留空的效果一致）。只认带等号的 `DEFINER=`，`SQL SECURITY DEFINER` 不动。
fn strip_mysql_definer(ddl: &str) -> String {
    let lower = ddl.to_ascii_lowercase();
    let marker = "definer=";
    let Some(at) = lower.find(marker) else {
        return ddl.to_string();
    };
    let account_start = at + marker.len();
    let rest = &ddl[account_start..];
    // 账号部分（可能带反引号 / 引号）到下一个空白为止。
    let account_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    // DEFINER 前面的空白一并去掉（账号后面本来还跟着一个），免得留下两个连续空格。
    let mut start = at;
    while start > 0 && ddl[..start].ends_with(char::is_whitespace) {
        start -= 1;
    }
    format!("{}{}", &ddl[..start], &rest[account_end..])
}

/// 表结构段：可选 `DROP … IF EXISTS` → `CREATE SEQUENCE IF NOT EXISTS …`（PG 列默认值
/// 引用的序列）→ 建表语句。视图只能 `DROP VIEW`（物化视图是 `DROP MATERIALIZED VIEW`）。
///
/// 序列必须建在建表语句**之前**（默认值要引用它）、`DROP TABLE` **之后**：目标库里
/// 随表存在的同名序列（serial 的序列归列所有，会随表一起被 DROP 掉）得先让位。
fn render_ddl_section(
    ddl: &str,
    insert_target: &str,
    sequences: &[super::DdlSequence],
    with_drop: bool,
) -> String {
    let mut out =
        String::from("-- ----------------------------\n-- 表结构\n-- ----------------------------\n");
    if with_drop {
        out.push_str(&drop_stmt_for_ddl(ddl, insert_target));
    }
    if sequences.iter().any(|s| s.create) {
        out.push_str("-- 列默认值引用的序列（建表语句之前必须先存在）\n");
        for seq in sequences.iter().filter(|s| s.create) {
            out.push_str(&format!(
                "CREATE SEQUENCE IF NOT EXISTS {};\n",
                seq.name_sql
            ));
        }
    }
    out.push_str(ddl);
    out
}

/// 数据段之后要执行的语句：把 PG 序列的计数器拨到已导入数据的最大值之后
/// （`setval(…, max + 1, false)`，与 pg_dump 的效果一致），否则导入后再插入会从 1
/// 开始、撞上已导入的主键。表为空时拨回从 1 开始。没有序列则为空串。
fn render_after_data(sequences: &[super::DdlSequence], table_ref: &str) -> String {
    if sequences.is_empty() {
        return String::new();
    }
    let mut out = String::from("-- 序列计数器拨到已导入数据的最大值之后\n");
    for seq in sequences {
        let maxes: Vec<String> = seq.columns.iter().map(|c| format!("max({c})")).collect();
        out.push_str(&format!(
            "SELECT setval('{seq}', (SELECT coalesce(greatest({maxes}), 0) + 1 FROM {table}), false);\n",
            seq = seq.name_sql,
            maxes = maxes.join(", "),
            table = table_ref,
        ));
    }
    out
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

/// 写出单个表/查询的数据段（流式读取 + 批量 INSERT），返回写出的行数增量。
/// `rows_total` 维护整个导出文件的累计行数并定期回调 `on_progress`。
#[allow(clippy::too_many_arguments)]
async fn write_item_data<W, F>(
    sink: &mut Sink<'_, W>,
    conn: &DbConnHandle,
    dialect: Dialect,
    item: &ExportItem,
    select: &str,
    cancel: &CancellationToken,
    rows_total: &mut u64,
    last_progress: &mut Instant,
    on_progress: &mut F,
) -> AppResult<()>
where
    W: AsyncWrite + Unpin,
    F: FnMut(u64),
{
    sink.put(&format!(
        "\n-- ----------------------------\n-- 数据: {}\n-- ----------------------------\n",
        item.object
    ))
    .await?;

    // 生产端（读库）在独立任务里跑，行经有界通道送到这里写文件。
    let (tx, mut rx) = mpsc::channel::<DumpMsg>(DUMP_CHANNEL_CAPACITY);
    let producer_conn = conn.clone();
    let select = select.to_string();
    let current_db = conn.current_db();
    let producer = tokio::spawn(async move {
        producer_conn
            .dump_rows(&select, current_db.as_deref(), tx)
            .await
    });

    let mut batch: Option<InsertBatch> = None;
    let mut failure: Option<AppError> = None;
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
                batch = Some(InsertBatch::new(dialect, &item.insert_target, &columns))
            }
            DumpMsg::Row(literals) => {
                if let Some(b) = batch.as_mut() {
                    if let Some(stmt) = b.push(&literals) {
                        if let Err(e) = sink.put(&stmt).await {
                            failure = Some(e);
                            break;
                        }
                    }
                    *rows_total += 1;
                }
                if last_progress.elapsed() >= PROGRESS_INTERVAL {
                    on_progress(*rows_total);
                    *last_progress = Instant::now();
                }
            }
        }
    }
    // 写入端先放弃（出错 / 取消）时关掉接收端，并直接中止读库任务：它可能正卡在
    // 一条慢查询里等服务器，等它自己结束可能要很久。中止会丢掉那条独占连接
    //（随之关闭，服务器端的查询也被终止），不会把带残留结果集的连接还回池里。
    drop(rx);
    if let Some(e) = failure {
        producer.abort();
        let _ = producer.await;
        return Err(e);
    }
    match producer.await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(e) => {
            return Err(AppError::Storage(format!("导出任务异常结束：{e}")));
        }
    }
    if let Some(b) = batch.as_mut() {
        if let Some(stmt) = b.finish() {
            sink.put(&stmt).await?;
        }
    }
    on_progress(*rows_total);
    Ok(())
}

/// 写出整个文件：文件头 → 会话设置 → [PG 多表前置解绑] → 各表（结构 + 数据 + 序列 + 索引/注释）
/// → 各视图 → 统一外键约束 → 结尾。返回 `(字节数, 总行数)`。
#[allow(clippy::too_many_arguments)]
async fn write_dump<W, F>(
    writer: &mut tokio::io::BufWriter<W>,
    conn: &DbConnHandle,
    dialect: Dialect,
    source: &str,
    plan: &ExportPlan,
    prepared: &[PreparedItem],
    skipped_views: &[String],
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
    if !skipped_views.is_empty() {
        sink.put(&format!(
            "-- 已跳过视图（仅数据模式不导视图）: {}\n",
            skipped_views.join("、")
        ))
        .await?;
    }

    let has_data = prepared.iter().any(|p| p.item.select.is_some());
    // MySQL / SQLite 多表含 DDL（即使仅结构）也关闭外键检查：DROP TABLE 时可能存在
    // 跨表外键顺序依赖；PG 不依赖此开关，靠外键后置与前置 DROP CONSTRAINT 处理。
    let need_session_guard = has_data
        || (plan.multi
            && plan.with_ddl
            && matches!(dialect, Dialect::MySql | Dialect::Sqlite));
    if need_session_guard {
        sink.put(session_prelude(dialect)).await?;
    }

    // PG 自定义 schema（非 public）：导入全新空库前先确保 schema 存在。
    if dialect == Dialect::Postgres && plan.with_ddl {
        let mut custom_schemas: Vec<&str> = Vec::new();
        for p in prepared {
            if let Some(s) = p.item.pg_custom_schema.as_deref() {
                if !custom_schemas.contains(&s) {
                    custom_schemas.push(s);
                }
            }
        }
        if !custom_schemas.is_empty() {
            sink.put("\n-- 创建自定义 schema\n").await?;
            for s in custom_schemas {
                sink.put(&format!("CREATE SCHEMA IF NOT EXISTS {s};\n"))
                    .await?;
            }
        }
    }

    // PG 多表覆盖导出：先按视图依赖逆序删掉视图、再解绑外键，防止旧库里存在跨表/跨视图
    // 引用导致 DROP TABLE 报错。
    let all_fks: Vec<&super::DdlForeignKey> = prepared
        .iter()
        .filter_map(|p| p.ddl.as_ref())
        .flat_map(|d| d.foreign_keys.iter())
        .collect();
    if dialect == Dialect::Postgres && plan.multi && plan.with_ddl && plan.drop_table {
        let view_drops: Vec<String> = prepared
            .iter()
            .rev()
            .filter(|p| p.is_view)
            .filter_map(|p| {
                p.ddl
                    .as_ref()
                    .map(|d| drop_stmt_for_ddl(&d.ddl, &p.item.insert_target))
            })
            .collect();
        if !view_drops.is_empty() || !all_fks.is_empty() {
            sink.put(
                "\n-- ----------------------------\n\
                 -- 预清理：解除依赖视图与外键（避免 DROP TABLE 因跨表引用失败）\n\
                 -- ----------------------------\n",
            )
            .await?;
            for stmt in &view_drops {
                sink.put(stmt).await?;
            }
            for fk in &all_fks {
                sink.put(&fk.drop_if_exists_sql()).await?;
                sink.put("\n").await?;
            }
        }
    }

    let mut rows: u64 = 0;
    let mut last_progress = Instant::now();
    for p in prepared {
        if cancel.is_cancelled() {
            return Err(AppError::InvalidInput("导出已取消".into()));
        }
        if let Some(ddl) = &p.ddl {
            sink.put("\n").await?;
            if plan.multi {
                sink.put(&format!("-- 对象: {}\n", p.item.object)).await?;
            }
            let section = render_ddl_section(
                &ddl.ddl,
                &p.item.insert_target,
                &ddl.sequences,
                plan.drop_table,
            );
            sink.put(&section).await?;
        }
        if let Some(select) = &p.item.select {
            write_item_data(
                &mut sink,
                conn,
                dialect,
                &p.item,
                select,
                cancel,
                &mut rows,
                &mut last_progress,
                on_progress,
            )
            .await?;
        }
        if let Some(ddl) = &p.ddl {
            if p.item.select.is_some() {
                let after = render_after_data(&ddl.sequences, &p.item.table_ref);
                if !after.is_empty() {
                    sink.put("\n").await?;
                    sink.put(&after).await?;
                }
            }
            if !ddl.post_ddl.is_empty() {
                sink.put("\n-- 索引与注释\n").await?;
                for stmt in &ddl.post_ddl {
                    sink.put(stmt).await?;
                    sink.put("\n").await?;
                }
            }
        }
    }

    if !all_fks.is_empty() {
        sink.put(
            "\n-- ----------------------------\n\
             -- 外键约束（数据导入完成后统一添加）\n\
             -- ----------------------------\n",
        )
        .await?;
        for fk in &all_fks {
            sink.put(&fk.add_sql).await?;
            sink.put("\n").await?;
        }
    }

    sink.put(&format!("\n-- 导出结束：{rows} 行\n")).await?;
    if need_session_guard {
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
        // 空 BLOB 必须是 x''（`0x` 在 MySQL 里是列名，导入会报 Unknown column '0x'）。
        assert_eq!(literal(d, Binary, RawCell::Bytes(&[])), "x''");
        assert_eq!(literal(d, Binary, RawCell::Text("")), "x''");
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
        assert_eq!(plan.items.len(), 1);
        assert_eq!(plan.items[0].insert_target, "`orders`");
        assert_eq!(
            plan.items[0].select.as_deref(),
            Some("SELECT * FROM `app`.`orders` WHERE status = 1")
        );
        let ddl = plan.items[0].ddl.as_ref().unwrap();
        assert_eq!(ddl.database.as_deref(), Some("app"));
        assert_eq!(ddl.table, "orders");

        // PG：public schema 省略插入前缀；非 public schema 保留 schema 前缀，避免跨 schema 同名表冲突。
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
            plan.items[0].select.as_deref(),
            Some("SELECT * FROM \"public\".\"users\"")
        );
        assert_eq!(plan.items[0].insert_target, "\"users\"");
        let ddl = plan.items[0].ddl.as_ref().unwrap();
        assert!(ddl.database.is_none());
        assert_eq!(ddl.table, "public.users");

        let non_pub = ExportPlan::build(
            Dialect::Postgres,
            &ExportSpec {
                table: Some("app.users".into()),
                with_ddl: true,
                with_data: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(non_pub.items[0].insert_target, "\"app\".\"users\"");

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
            plan.items[0].select.as_deref(),
            Some("SELECT * FROM `t` WHERE a > 1 ORDER BY id LIMIT 10")
        );
        assert!(plan.items[0].ddl.is_none());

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
        assert!(plan.items[0].select.is_none());

        // 多表模式：去重保序、生成多表摘要、拒绝 filter 与空数组。
        let multi = ExportPlan::build(
            Dialect::MySql,
            &ExportSpec {
                tables: Some(vec![
                    "app.users".into(),
                    "app.orders".into(),
                    "app.users".into(),
                    "app.items".into(),
                    "app.logs".into(),
                ]),
                with_ddl: true,
                with_data: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(multi.multi);
        assert_eq!(multi.items.len(), 4);
        assert_eq!(
            multi.object,
            "4 张表（`app`.`users`、`app`.`orders`、`app`.`items` 等）"
        );
        assert!(ExportPlan::build(
            Dialect::MySql,
            &ExportSpec {
                tables: Some(vec!["a".into(), "b".into()]),
                filter: Some("id > 1".into()),
                with_data: true,
                ..Default::default()
            }
        )
        .unwrap_err()
        .to_string()
        .contains("多表导出不支持过滤条件"));
        assert!(ExportPlan::build(
            Dialect::MySql,
            &ExportSpec {
                tables: Some(vec![]),
                with_data: true,
                ..Default::default()
            }
        )
        .unwrap_err()
        .to_string()
        .contains("tables 不能为空"));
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
        assert_eq!(plan.items[0].insert_target, "`t_summary`");
        assert_eq!(plan.object, "查询结果 → 表 `t_summary`");
        assert!(plan.items[0]
            .select
            .as_deref()
            .unwrap()
            .contains("SELECT id, name FROM t WHERE x = ';'"));
        assert!(plan.items[0].ddl.is_none());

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
        .contains("只能选其一"));
        assert!(err(&ExportSpec {
            table: Some("t".into()),
            tables: Some(vec!["t".into()]),
            with_data: true,
            ..Default::default()
        })
        .contains("只能选其一"));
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
        // 过滤条件里不能再写语句：多条全是查询的写法能过只读校验，但 PG 的简单查询
        // 协议会真的返回多个结果集。结尾单独的分号不算。
        let e = err(&ExportSpec {
            table: Some("t".into()),
            filter: Some("1; SELECT 2".into()),
            with_data: true,
            ..Default::default()
        });
        assert!(e.contains("过滤条件"), "{e}");
        let ok = ExportPlan::build(
            Dialect::Postgres,
            &ExportSpec {
                table: Some("t".into()),
                filter: Some("a > 1;".into()),
                with_data: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ok.items[0].select.as_deref().unwrap().ends_with("WHERE a > 1"));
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
        assert_eq!(lite.items[0].select.as_deref(), Some("SELECT * FROM \"订单\""));
        assert_eq!(lite.items[0].insert_target, "\"订单\"");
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

    /// 表结构段：表是 DROP TABLE，视图是 DROP VIEW；建表语句原样跟在后面；PG 的序列
    /// 建在 DROP 之后、建表之前；关闭 with_drop 时不写 DROP 语句。
    #[test]
    fn ddl_section_picks_drop_kind() {
        let s = render_ddl_section(
            "CREATE TABLE `t` (\n  `id` int NOT NULL\n);\n",
            "`t`",
            &[],
            true,
        );
        assert!(s.starts_with("-- ----------------------------\n-- 表结构\n"));
        assert!(s.contains("DROP TABLE IF EXISTS `t`;\nCREATE TABLE `t` ("));

        // 关闭 drop_table：不写 DROP TABLE，直接写建表语句。
        let no_drop = render_ddl_section(
            "CREATE TABLE `t` (\n  `id` int NOT NULL\n);\n",
            "`t`",
            &[],
            false,
        );
        assert!(!no_drop.contains("DROP TABLE"), "{no_drop}");
        assert!(no_drop.contains("-- 表结构\n-- ----------------------------\nCREATE TABLE `t` ("));

        let v = render_ddl_section(
            "CREATE ALGORITHM=UNDEFINED VIEW `v` AS select 1;\n",
            "`v`",
            &[],
            true,
        );
        assert!(v.contains("DROP VIEW IF EXISTS `v`;"));
        let v_no_drop = render_ddl_section(
            "CREATE ALGORITHM=UNDEFINED VIEW `v` AS select 1;\n",
            "`v`",
            &[],
            false,
        );
        assert!(!v_no_drop.contains("DROP VIEW"), "{v_no_drop}");

        let seq = super::super::DdlSequence {
            name_sql: "\"t_id_seq\"".into(),
            columns: vec!["\"id\"".into()],
            create: true,
        };
        let pg = render_ddl_section(
            "CREATE TABLE \"t\" (\n  \"id\" integer\n);\n",
            "\"t\"",
            &[seq.clone()],
            true,
        );
        let drop_at = pg.find("DROP TABLE IF EXISTS \"t\";").unwrap();
        let seq_at = pg
            .find("CREATE SEQUENCE IF NOT EXISTS \"t_id_seq\";")
            .unwrap();
        let create_at = pg.find("CREATE TABLE \"t\" (").unwrap();
        assert!(drop_at < seq_at && seq_at < create_at, "{pg}");

        // PG 关闭 drop_table 时仍要保留序列创建，再跟建表语句。
        let pg_no_drop = render_ddl_section(
            "CREATE TABLE \"t\" (\n  \"id\" integer\n);\n",
            "\"t\"",
            &[seq.clone()],
            false,
        );
        assert!(!pg_no_drop.contains("DROP TABLE"), "{pg_no_drop}");
        assert!(
            pg_no_drop.find("CREATE SEQUENCE IF NOT EXISTS").unwrap()
                < pg_no_drop.find("CREATE TABLE \"t\" (").unwrap()
        );

        // 自增列的隐式序列：不写 CREATE（随建表语句创建，提前建会与建表冲突），
        // 但数据之后同样要拨计数器。
        let identity_seq = super::super::DdlSequence {
            name_sql: "\"public\".\"t_id_seq\"".into(),
            columns: vec!["\"id\"".into()],
            create: false,
        };
        let only_identity = [identity_seq];
        let identity = render_ddl_section(
            "CREATE TABLE \"t\" (\n  \"id\" integer GENERATED BY DEFAULT AS IDENTITY\n);\n",
            "\"t\"",
            &only_identity,
            true,
        );
        assert!(!identity.contains("CREATE SEQUENCE"), "{identity}");
        let after = render_after_data(&only_identity, "\"t\"");
        assert!(
            after.contains("SELECT setval('\"public\".\"t_id_seq\"'"),
            "{after}"
        );

        // 序列计数器：拨到各使用列最大值的下一个；表为空时从 1 开始。
        let after = render_after_data(&[seq], "\"public\".\"t\"");
        assert_eq!(
            after,
            "-- 序列计数器拨到已导入数据的最大值之后\n\
             SELECT setval('\"t_id_seq\"', (SELECT coalesce(greatest(max(\"id\")), 0) + 1 FROM \"public\".\"t\"), false);\n"
        );
        assert_eq!(render_after_data(&[], "\"t\""), "");
    }

    /// 多语句只读校验：单条只读放行；多语句里夹带写操作必须被拦下，不能被首条 SELECT 掩护。
    #[test]
    fn sql_readonly_violation_catches_multi_statement_writes() {
        assert!(sql_readonly_violation("SELECT 1; SHOW TABLES;", "mysql").is_none());
        assert!(sql_readonly_violation("USE app; SELECT * FROM t", "mysql").is_none());
        assert!(sql_readonly_violation("   -- only comment\n", "postgres").is_none());
        assert!(
            sql_readonly_violation("SELECT 1; DROP TABLE users", "mysql").is_some(),
            "多语句里夹带 DROP 必须拦截"
        );
        assert!(
            sql_readonly_violation("SELECT 1; DELETE FROM users WHERE id = 1", "postgres")
                .is_some(),
            "多语句里夹带 DELETE 必须拦截"
        );
        assert!(
            sql_readonly_violation(
                "WITH d AS (DELETE FROM users RETURNING *) SELECT * FROM d",
                "postgres"
            )
            .is_some(),
            "数据修改 CTE 必须拦截"
        );
    }

    /// MySQL 视图定义里的 DEFINER 账号要去掉（没有 SUPER 权限的账号导入会失败）；
    /// `SQL SECURITY DEFINER` 不是账号子句，不能误删。
    #[test]
    fn mysql_view_definer_is_stripped() {
        let ddl = "CREATE ALGORITHM=UNDEFINED DEFINER=`root`@`localhost` SQL SECURITY DEFINER VIEW `v` AS select `kinds`.`id` AS `id` from `kinds`";
        assert_eq!(
            strip_mysql_definer(ddl),
            "CREATE ALGORITHM=UNDEFINED SQL SECURITY DEFINER VIEW `v` AS select `kinds`.`id` AS `id` from `kinds`"
        );
        assert_eq!(
            strip_mysql_definer("CREATE DEFINER=\"app\"@\"%\" VIEW `v` AS select 1"),
            "CREATE VIEW `v` AS select 1"
        );
        assert_eq!(
            strip_mysql_definer("CREATE TABLE `t` (`id` int)"),
            "CREATE TABLE `t` (`id` int)"
        );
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
    /// 视图依赖拓扑排序 + 跨 schema/跨库视图精确判定（不误伤同名普通表）。
    #[test]
    fn view_sort_and_scoped_view_matching() {
        let mk = |dialect: Dialect, name: &str, ddl: &str| PreparedItem {
            item: build_table_item(dialect, name, None, true, false).unwrap(),
            ddl: Some(DdlText {
                ddl: ddl.to_string(),
                sequences: Vec::new(),
                post_ddl: Vec::new(),
                foreign_keys: Vec::new(),
                is_view: true,
            }),
            is_view: true,
        };
        // 字母靠前的 a_top 依赖 z_mid，z_mid 依赖 m_base；v1 不应误命中 v10。
        let sorted = sort_views_by_dependency(vec![
            mk(Dialect::Postgres, "public.a_top", "CREATE VIEW \"public\".\"a_top\" AS SELECT * FROM \"public\".\"z_mid\";"),
            mk(Dialect::Postgres, "public.v10", "CREATE VIEW \"public\".\"v10\" AS SELECT 10;"),
            mk(Dialect::Postgres, "public.v1", "CREATE VIEW \"public\".\"v1\" AS SELECT * FROM v10;"),
            mk(Dialect::Postgres, "public.z_mid", "CREATE VIEW \"public\".\"z_mid\" AS SELECT * FROM m_base;"),
            mk(Dialect::Postgres, "public.m_base", "CREATE VIEW \"public\".\"m_base\" AS SELECT 1;"),
        ]);
        let names: Vec<&str> = sorted.iter().map(|v| v.item.short_name_lower.as_str()).collect();
        let pos = |k: &str| names.iter().position(|&x| x == k).unwrap();
        assert!(pos("m_base") < pos("z_mid") && pos("z_mid") < pos("a_top"), "{names:?}");
        assert!(pos("v10") < pos("v1"), "{names:?}");

        // 跨 schema / 跨库同名普通表不能被视图清单误判跳过。
        let mut pg_views = HashSet::new();
        pg_views.insert((None, "public.summary".into()));
        let pub_v = build_table_item(Dialect::Postgres, "public.summary", None, false, true).unwrap();
        let bare_v = build_table_item(Dialect::Postgres, "summary", None, false, true).unwrap();
        let other_tbl = build_table_item(Dialect::Postgres, "analytics.summary", None, false, true).unwrap();
        assert!(is_item_a_view(Dialect::Postgres, &pub_v, &pg_views));
        assert!(is_item_a_view(Dialect::Postgres, &bare_v, &pg_views));
        assert!(!is_item_a_view(Dialect::Postgres, &other_tbl, &pg_views));

        let mut mysql_views = HashSet::new();
        mysql_views.insert((Some("db1".into()), "orders".into()));
        let db1_v = build_table_item(Dialect::MySql, "db1.orders", None, false, true).unwrap();
        let db2_t = build_table_item(Dialect::MySql, "db2.orders", None, false, true).unwrap();
        assert!(is_item_a_view(Dialect::MySql, &db1_v, &mysql_views));
        assert!(!is_item_a_view(Dialect::MySql, &db2_t, &mysql_views));
    }

    /// SQLite 多表 + 视图端到端导出再导入：故意把二级视图、一级视图与子表排在父表之前，
    /// 验证普通表排在视图前、被依赖视图排在依赖视图前、仅数据多表自动跳过视图。
    #[tokio::test]
    async fn sqlite_multi_table_and_view_export_round_trip() {
        let dir =
            std::env::temp_dir().join(format!("xterm-sqlfile-multi-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src_db, dst_db, dump_full, dump_data) = (
            dir.join("src.db"),
            dir.join("dst.db"),
            dir.join("full.sql"),
            dir.join("data_only.sql"),
        );
        let setup = rusqlite::Connection::open(&src_db).unwrap();
        setup
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
                 CREATE TABLE orders (
                     id INTEGER PRIMARY KEY,
                     user_id INTEGER NOT NULL REFERENCES users(id),
                     amount INTEGER NOT NULL
                 );
                 CREATE VIEW order_summary AS
                     SELECT o.id, u.name, o.amount FROM orders o JOIN users u ON u.id = o.user_id;
                 CREATE VIEW a_top_summary AS
                     SELECT name, sum(amount) AS total FROM order_summary GROUP BY name;
                 INSERT INTO users VALUES (1, 'Alice'), (2, 'Bob');
                 INSERT INTO orders VALUES (10, 1, 99), (11, 2, 180);",
            )
            .unwrap();
        drop(setup);

        let src = open_sqlite(&src_db);
        let dst = open_sqlite(&dst_db);
        let cancel = CancellationToken::new();

        // 1) 结构 + 数据：故意把二级视图、一级视图和子表放在父表前面。
        let summary = export_to_file(
            &src,
            "sqlite-src",
            &ExportSpec {
                tables: Some(vec![
                    "a_top_summary".into(),
                    "order_summary".into(),
                    "orders".into(),
                    "users".into(),
                ]),
                with_ddl: true,
                drop_table: true,
                with_data: true,
                ..Default::default()
            },
            dump_full.to_str().unwrap(),
            &cancel,
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(summary.rows, 4);
        let text = std::fs::read_to_string(&dump_full).unwrap();
        assert!(
            text.find("CREATE TABLE users").unwrap()
                < text.find("CREATE VIEW order_summary").unwrap()
                && text.find("CREATE VIEW order_summary").unwrap()
                    < text.find("CREATE VIEW a_top_summary").unwrap(),
            "必须按 普通表 → 一级视图 → 二级视图 顺序创建:\n{text}"
        );
        let stmts = split_script(&text, "sqlite");
        let outcome = source(&dst, &stmts, &cancel, |_, _| {}).await.unwrap();
        assert!(outcome.success(), "{:?}", outcome.failure);
        let check = dst
            .execute("SELECT name, total FROM a_top_summary ORDER BY name", 10)
            .await
            .unwrap();
        assert_eq!(
            check.rows,
            vec![row(&["Alice", "99"]), row(&["Bob", "180"])]
        );

        // 2) 仅数据多表导出：自动跳过视图，不生成 `INSERT INTO "order_summary"`。
        let summary2 = export_to_file(
            &src,
            "sqlite-src",
            &ExportSpec {
                tables: Some(vec!["order_summary".into(), "users".into()]),
                with_ddl: false,
                with_data: true,
                ..Default::default()
            },
            dump_data.to_str().unwrap(),
            &cancel,
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(summary2.rows, 2);
        let text2 = std::fs::read_to_string(&dump_data).unwrap();
        assert!(text2.contains("已跳过视图"), "{text2}");
        assert!(!text2.contains("INSERT INTO \"order_summary\""), "{text2}");

        src.close().await;
        dst.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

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

    // -----------------------------------------------------------------------
    // 真实数据库集成测试（默认忽略）。设置环境变量后运行：
    //
    //   XT_TEST_PG_URL=postgres://user:pass@host:port/db \
    //   XT_TEST_MYSQL_URL=mysql://user:pass@host:port \
    //   cargo test --lib -- --ignored --nocapture sqlfile_real
    //
    // 测试会在服务器上建 / 删 `xt_export_src`、`xt_export_dst` 两个库，请只对
    // 一次性的测试实例运行。
    // -----------------------------------------------------------------------

    /// 解析 `scheme://user:pass@host:port/db` → `(host, port, user, pass, db)`。
    fn parse_db_url(url: &str) -> (String, u16, String, String, String) {
        let rest = url
            .split_once("://")
            .unwrap_or_else(|| panic!("缺少 scheme：{url}"))
            .1;
        let (user_pass, rest) = rest
            .split_once('@')
            .unwrap_or_else(|| panic!("缺少 user:pass@：{url}"));
        let (user, pass) = user_pass.split_once(':').unwrap_or((user_pass, ""));
        let (host_port, db) = rest.split_once('/').unwrap_or((rest, ""));
        let (host, port) = host_port.rsplit_once(':').unwrap_or((host_port, ""));
        (
            host.to_string(),
            port.parse().unwrap_or_else(|_| panic!("端口无效：{url}")),
            user.to_string(),
            pass.to_string(),
            db.to_string(),
        )
    }

    async fn open_pg(url: &str, db: &str) -> DbConnHandle {
        let (host, port, user, pass, _) = parse_db_url(url);
        DbConnHandle::Postgres(Arc::new(
            crate::database::postgres::connect_direct(&host, port, &user, &pass, Some(db))
                .await
                .unwrap(),
        ))
    }

    async fn open_mysql(url: &str, db: Option<&str>) -> DbConnHandle {
        let (host, port, user, pass, _) = parse_db_url(url);
        DbConnHandle::MySql(Arc::new(
            crate::database::mysql::connect_direct(&host, port, &user, &pass, db)
                .await
                .unwrap(),
        ))
    }

    /// 把一条查询的结果以「仅数据」方式导出的文本（去掉带时间戳的文件头）。导入
    /// 前后各导一次再逐字节比对——所有列类型的值都经过「服务器渲染文本 → 字面量
    /// → 重新解析 → 再渲染」一整圈，任何一处转义或分类不对都会在这里露出来。
    async fn data_dump_text(
        conn: &DbConnHandle,
        sql: &str,
        insert_into: &str,
        dir: &Path,
        name: &str,
    ) -> String {
        let path = dir.join(name);
        let spec = ExportSpec {
            sql: Some(sql.to_string()),
            insert_into: Some(insert_into.to_string()),
            with_ddl: false,
            with_data: true,
            ..Default::default()
        };
        export_to_file(
            conn,
            "cmp",
            &spec,
            path.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        // 文件头以空行结束；之后的内容与时间戳无关。
        text.split_once("\n\n")
            .map(|(_, body)| body.to_string())
            .unwrap_or_default()
    }

    /// 导出一张表（结构和数据）→ 读回 → source 到另一个库。返回
    /// `(导出文件文本, 导入的语句数, 导出摘要)`。
    async fn export_and_import(
        src: &DbConnHandle,
        dst: &DbConnHandle,
        table: &str,
        kind: &str,
        dir: &Path,
        name: &str,
    ) -> (String, usize, ExportSummary) {
        let dump = dir.join(name);
        let spec = ExportSpec {
            table: Some(table.to_string()),
            with_ddl: true,
            with_data: true,
            ..Default::default()
        };
        let summary = export_to_file(
            src,
            "集成测试",
            &spec,
            dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        let file = read_sql_script(dump.to_str().unwrap()).unwrap();
        let stmts = split_script(&file.text, kind);
        let outcome = source(dst, &stmts, &CancellationToken::new(), |_, _| {})
            .await
            .unwrap();
        assert!(outcome.success(), "导入失败：{:#?}", outcome.failure);
        assert_eq!(outcome.executed, stmts.len());
        (file.text, stmts.len(), summary)
    }

    /// 执行一条恰好返回 1 行 1 列的查询，取该格的文本。
    async fn scalar(conn: &DbConnHandle, sql: &str) -> String {
        let qr = conn.execute(sql, 1).await.unwrap();
        assert_eq!(qr.rows.len(), 1, "{sql} 应返回 1 行");
        qr.rows[0][0].clone()
    }

    /// 在 `dst` 上执行一段脚本并断言全部成功，返回执行结果。
    async fn run_ok(dst: &DbConnHandle, script: &str, kind: &str) -> SourceOutcome {
        let out = source(
            dst,
            &split_script(script, kind),
            &CancellationToken::new(),
            |_, _| {},
        )
        .await
        .unwrap();
        assert!(out.success(), "脚本应全部成功：{:#?}", out.failure);
        out
    }

    /// PostgreSQL 17+：各种列类型导出 → 导入后逐字节一致；限定名表的建表语句分段
    /// 引用；会话状态在语句间保持（临时表 / 事务）；失败时未提交事务回滚；脚本的
    /// 会话设置不泄漏回连接池；where 过滤；视图；多行 INSERT 分批。
    #[tokio::test]
    #[ignore = "需要真实的 PostgreSQL：设置 XT_TEST_PG_URL 后运行"]
    async fn sqlfile_real_pg_round_trip() {
        let url = std::env::var("XT_TEST_PG_URL")
            .expect("设置 XT_TEST_PG_URL=postgres://user:pass@host:port/db");
        let dir = std::env::temp_dir().join(format!("xterm-sqlfile-pg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (host, port, user, pass, admin_db) = parse_db_url(&url);

        // 用维护库建两个干净的库：源库造数据，目标库用来验证导入。
        let admin = DbConnHandle::Postgres(Arc::new(
            crate::database::postgres::connect_direct(&host, port, &user, &pass, Some(&admin_db))
                .await
                .unwrap(),
        ));
        for db in ["xt_export_src", "xt_export_dst"] {
            admin
                .execute(&format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"), 1)
                .await
                .unwrap();
            admin
                .execute(&format!("CREATE DATABASE {db}"), 1)
                .await
                .unwrap();
        }
        let src = open_pg(&url, "xt_export_src").await;
        let dst = open_pg(&url, "xt_export_dst").await;

        for stmt in [
            r#"CREATE TABLE kinds (
                id       serial PRIMARY KEY,
                small    smallint,
                big      bigint,
                ratio    real,
                precise  double precision,
                money    numeric(12,3),
                flag     boolean,
                txt      text,
                vc       varchar(40),
                fixed    char(5),
                raw      bytea,
                doc      jsonb,
                docj     json,
                uid      uuid,
                ts       timestamp,
                tstz     timestamptz,
                d        date,
                t        time,
                span     interval,
                tags     text[],
                nums     integer[][],
                val      numeric(10,2)
            )"#,
            // E'' 里是真实的换行 / 制表符 / 反斜杠；标准字符串里的 \n 是两个字符。
            r#"INSERT INTO kinds VALUES
            (1, -32768, 9223372036854775807, 1.5, -0.25, 123456.789, true,
             E'it''s "quoted" \\ back\nline2\ttab', '中文é', 'ab', '\x00ff10',
             '{"a": 1, "b": [true, null]}'::jsonb, '[1, 2]'::json,
             '6f7c1d3e-0b2a-4c55-9d8e-1234567890ab',
             '2026-12-02 10:20:30.123456', '2026-12-02 10:20:30.123456+05:30',
             '2026-01-31', '23:59:59.999', '1 year 2 mons 3 days 04:05:06.7',
             ARRAY['a', 'it''s', NULL, 'x,y'], ARRAY[[1,2],[3,NULL]], -12.34),
            (2, NULL, NULL, 'NaN'::real, 'Infinity'::double precision, -0.0005, false,
             '', 'line1\nline2', '', '\x', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
             NULL, NULL, 0)"#,
        ] {
            src.execute(stmt, 1).await.unwrap();
        }
        // 上面是显式指定 id 插入的，源库的序列没被推进：对齐到最大 id，后面才能自动编号。
        src.execute(
            "SELECT setval('kinds_id_seq', (SELECT max(id) FROM kinds))",
            1,
        )
        .await
        .unwrap();

        // 导出 → 导入 → 逐字节比对。
        let cmp_sql = "SELECT * FROM kinds ORDER BY id";
        let before = data_dump_text(&src, cmp_sql, "kinds", &dir, "cmp_src.sql").await;
        let (text, _, summary) = export_and_import(
            &src,
            &dst,
            "public.kinds",
            "postgres",
            &dir,
            "dump_kinds.sql",
        )
        .await;
        assert_eq!(summary.rows, 2);
        assert!(
            text.contains("DROP TABLE IF EXISTS \"kinds\";")
                && text.contains("CREATE TABLE \"public\".\"kinds\" ("),
            "限定名要分段引用：{text}"
        );
        assert!(
            text.contains("SET standard_conforming_strings = on;"),
            "{text}"
        );
        assert!(
            text.contains("INSERT INTO \"kinds\" (\"id\", \"small\","),
            "{text}"
        );
        assert!(
            text.contains("'\\x00ff10'"),
            "bytea 按文本里的十六进制写出：{text}"
        );
        assert!(text.contains("''''") || text.contains("'it''s"), "{text}");
        let after = data_dump_text(&dst, cmp_sql, "kinds", &dir, "cmp_dst.sql").await;
        assert_eq!(before, after, "导入后的数据与源库不一致");

        // 数据量：2500+ 行 → 多行 INSERT 分批（每批 ≤ 500 行），再导一遍。
        src.execute(
            "INSERT INTO kinds (txt, val) SELECT 'row-' || g, g * 0.5 FROM generate_series(1, 2500) g",
            1,
        )
        .await
        .unwrap();
        let before = data_dump_text(&src, cmp_sql, "kinds", &dir, "cmp_src.sql").await;
        let (text, n_stmts, summary) = export_and_import(
            &src,
            &dst,
            "public.kinds",
            "postgres",
            &dir,
            "dump_kinds.sql",
        )
        .await;
        assert_eq!(summary.rows, 2502);
        let batches = text.matches("INSERT INTO \"kinds\"").count();
        assert_eq!(batches, 6, "2502 行按每 500 行一条语句应切成 6 条");
        assert!(n_stmts > batches);
        let after = data_dump_text(&dst, cmp_sql, "kinds", &dir, "cmp_dst.sql").await;
        assert_eq!(before, after);

        // where 过滤：只导一行。
        let dump = dir.join("filtered.sql");
        let spec = ExportSpec {
            table: Some("kinds".into()),
            filter: Some("id = 2".into()),
            with_ddl: false,
            with_data: true,
            ..Default::default()
        };
        let summary = export_to_file(
            &src,
            "s",
            &spec,
            dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(summary.rows, 1);

        // 视图：导出的是定义（CREATE VIEW … AS），不是列结构；即使要求导数据也只导
        // 定义（视图的查询结果写成 INSERT 导不回去）。
        src.execute("CREATE VIEW v_kinds AS SELECT id FROM kinds", 1)
            .await
            .unwrap();
        let dump = dir.join("view.sql");
        let spec = ExportSpec {
            table: Some("public.v_kinds".into()),
            with_ddl: true,
            with_data: true,
            ..Default::default()
        };
        let summary = export_to_file(
            &src,
            "s",
            &spec,
            dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(
            (summary.rows, summary.object.as_str()),
            (0, "视图 \"public\".\"v_kinds\"")
        );
        let text = std::fs::read_to_string(&dump).unwrap();
        assert!(
            text.contains(
                "DROP VIEW IF EXISTS \"v_kinds\";\nCREATE VIEW \"public\".\"v_kinds\" AS"
            ),
            "{text}"
        );
        assert!(
            !text.contains("INSERT INTO") && !text.contains("CREATE TABLE"),
            "{text}"
        );
        let (text, _, _) = export_and_import(
            &src,
            &dst,
            "public.v_kinds",
            "postgres",
            &dir,
            "dump_view.sql",
        )
        .await;
        assert!(
            text.contains("CREATE VIEW \"public\".\"v_kinds\" AS"),
            "{text}"
        );
        assert_eq!(
            scalar(&dst, "SELECT count(*) FROM v_kinds").await,
            scalar(&src, "SELECT count(*) FROM v_kinds").await
        );

        // 序列：文件里先建序列、数据之后把计数器拨到最大值之后——导入后不指定 id
        // 插入，拿到的正是已导入的最大 id + 1，而不是从 1 起撞主键。
        let dump = dir.join("dump_kinds.sql");
        assert!(
            text.find("CREATE SEQUENCE").is_none(),
            "视图的导出里不该有序列：{text}"
        );
        let full = std::fs::read_to_string(&dump).unwrap();
        let (drop_at, seq_at, create_at) = (
            full.find("DROP TABLE IF EXISTS \"kinds\";").unwrap(),
            full.find("CREATE SEQUENCE IF NOT EXISTS \"kinds_id_seq\";")
                .unwrap(),
            full.find("CREATE TABLE \"public\".\"kinds\" (").unwrap(),
        );
        assert!(
            drop_at < seq_at && seq_at < create_at,
            "序列要建在 DROP 之后、建表之前：{full}"
        );
        assert!(
            full.contains("SELECT setval('\"kinds_id_seq\"', (SELECT coalesce(greatest(max(\"id\")), 0) + 1 FROM \"public\".\"kinds\"), false);"),
            "{full}"
        );
        let max_id = scalar(&dst, "SELECT max(id) FROM kinds").await;
        src.execute("INSERT INTO kinds (txt) VALUES ('auto-id')", 1)
            .await
            .unwrap();
        dst.execute("INSERT INTO kinds (txt) VALUES ('auto-id')", 1)
            .await
            .unwrap();
        assert_eq!(
            scalar(&dst, "SELECT id FROM kinds WHERE txt = 'auto-id'").await,
            (max_id.trim().parse::<i64>().unwrap() + 1).to_string(),
            "导入后序列应接着已导入的最大 id"
        );

        // 自增列（IDENTITY）：按 BY DEFAULT 重建，不依赖外部序列，导入后继续自动编号。
        src.execute(
            "CREATE TABLE ident_t (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, v text)",
            1,
        )
        .await
        .unwrap();
        src.execute("INSERT INTO ident_t (v) VALUES ('a'), ('b')", 1)
            .await
            .unwrap();
        let before = data_dump_text(
            &src,
            "SELECT * FROM ident_t ORDER BY id",
            "ident_t",
            &dir,
            "cmp_src.sql",
        )
        .await;
        let (text, _, _) = export_and_import(
            &src,
            &dst,
            "public.ident_t",
            "postgres",
            &dir,
            "dump_ident.sql",
        )
        .await;
        assert!(
            text.contains("\"id\" integer GENERATED BY DEFAULT AS IDENTITY"),
            "{text}"
        );
        assert!(!text.contains("nextval"), "{text}");
        let after = data_dump_text(
            &dst,
            "SELECT * FROM ident_t ORDER BY id",
            "ident_t",
            &dir,
            "cmp_dst.sql",
        )
        .await;
        assert_eq!(before, after);
        dst.execute("INSERT INTO ident_t (v) VALUES ('c')", 1)
            .await
            .unwrap();
        assert_eq!(
            scalar(&dst, "SELECT id FROM ident_t WHERE v = 'c'").await,
            "3"
        );

        // 查询模式：一条查询的结果导出成 INSERT（insertInto 指定目标表），导入到
        // 目标库里事先建好的表。
        src.execute("CREATE TABLE copy_t (id int PRIMARY KEY, txt text)", 1)
            .await
            .unwrap();
        dst.execute("CREATE TABLE copy_t (id int PRIMARY KEY, txt text)", 1)
            .await
            .unwrap();
        let dump = dir.join("query.sql");
        let spec = ExportSpec {
            sql: Some("SELECT id, txt FROM kinds WHERE id <= 2 ORDER BY id".into()),
            insert_into: Some("copy_t".into()),
            with_ddl: false,
            with_data: true,
            ..Default::default()
        };
        let summary = export_to_file(
            &src,
            "s",
            &spec,
            dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(summary.rows, 2);
        let file = read_sql_script(dump.to_str().unwrap()).unwrap();
        assert!(
            !file.text.contains("CREATE TABLE") && !file.text.contains("DROP TABLE"),
            "{}",
            file.text
        );
        run_ok(&dst, &file.text, "postgres").await;
        assert_eq!(scalar(&dst, "SELECT count(*) FROM copy_t").await, "2");
        assert_eq!(
            scalar(&dst, "SELECT txt FROM copy_t WHERE id = 1").await,
            scalar(&src, "SELECT txt FROM kinds WHERE id = 1").await
        );

        // 仅结构：没有会话设置也没有数据；导入后是一张空表，自增从 1 开始。
        let dump = dir.join("schema.sql");
        let spec = ExportSpec {
            table: Some("public.ident_t".into()),
            with_ddl: true,
            with_data: false,
            ..Default::default()
        };
        let summary = export_to_file(
            &src,
            "s",
            &spec,
            dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(summary.rows, 0);
        let text = std::fs::read_to_string(&dump).unwrap();
        assert!(
            text.contains("CREATE TABLE \"public\".\"ident_t\" ("),
            "{text}"
        );
        assert!(
            !text.contains("INSERT INTO") && !text.contains("setval") && !text.contains("SET "),
            "{text}"
        );
        run_ok(&dst, &text, "postgres").await;
        assert_eq!(scalar(&dst, "SELECT count(*) FROM ident_t").await, "0");
        dst.execute("INSERT INTO ident_t (v) VALUES ('fresh')", 1)
            .await
            .unwrap();
        assert_eq!(
            scalar(&dst, "SELECT id FROM ident_t WHERE v = 'fresh'").await,
            "1"
        );

        // 空表：导出 → 导入不报错，序列计数器拨回从 1 开始。
        src.execute("CREATE TABLE empty_t (id serial PRIMARY KEY, v text)", 1)
            .await
            .unwrap();
        let (text, _, summary) = export_and_import(
            &src,
            &dst,
            "public.empty_t",
            "postgres",
            &dir,
            "dump_empty.sql",
        )
        .await;
        assert_eq!(summary.rows, 0);
        assert!(
            text.contains("SELECT setval('\"empty_t_id_seq\"'"),
            "{text}"
        );
        dst.execute("INSERT INTO empty_t (v) VALUES ('first')", 1)
            .await
            .unwrap();
        assert_eq!(scalar(&dst, "SELECT id FROM empty_t").await, "1");

        // 执行中途取消：已执行的不回滚，后续语句不再执行。
        let before: i64 = scalar(&dst, "SELECT count(*) FROM kinds")
            .await
            .trim()
            .parse()
            .unwrap();
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let out = source(
            &dst,
            &split_script(
                "INSERT INTO kinds (txt) VALUES ('c1');\n\
                 INSERT INTO kinds (txt) VALUES ('c2');\n\
                 INSERT INTO kinds (txt) VALUES ('c3');\n\
                 INSERT INTO kinds (txt) VALUES ('c4');\n",
                "postgres",
            ),
            &cancel,
            move |done, _| {
                if done == 2 {
                    trigger.cancel();
                }
            },
        )
        .await
        .unwrap();
        assert!(out.cancelled && out.failure.is_none(), "{out:?}");
        assert_eq!(out.executed, 2);
        let after: i64 = scalar(&dst, "SELECT count(*) FROM kinds")
            .await
            .trim()
            .parse()
            .unwrap();
        assert_eq!(after, before + 2, "取消前的两条已生效，之后的不执行");

        // 导出中途取消：读库任务被中止（独占连接随之关闭，服务端的慢查询终止），
        // 不完整的文件被删除，并且立刻返回——而不是等这条 200 × 50ms ≈ 10 秒的查询跑完。
        let slow = dir.join("slow.sql");
        let spec = ExportSpec {
            sql: Some("SELECT g AS id, pg_sleep(0.05) FROM generate_series(1, 200) g".into()),
            insert_into: Some("slow_t".into()),
            with_ddl: false,
            with_data: true,
            ..Default::default()
        };
        // 取消由外部触发（产品里是用户点「停止」→ 令牌）：消费循环每 200ms 轮询一次
        // 令牌，不依赖行到达——PG 的小行是等查询结束才一次性刷出的，不能靠进度回调。
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            trigger.cancel();
        });
        let started = std::time::Instant::now();
        let err = export_to_file(&src, "s", &spec, slow.to_str().unwrap(), &cancel, |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("取消"), "{err}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(6),
            "取消后应很快返回：{:?}",
            started.elapsed()
        );
        assert!(!slow.exists(), "不完整的文件应被删除");
        // 取消不影响连接上之后的操作。
        assert_eq!(scalar(&src, "SELECT 1").await, "1");

        // 会话状态在语句间保持：临时表 + 事务跨多条语句。
        run_ok(
            &dst,
            "BEGIN;\n\
             CREATE TEMP TABLE step (x int);\n\
             INSERT INTO step VALUES (7);\n\
             INSERT INTO kinds (txt) SELECT 'temp=' || x::text FROM step;\n\
             COMMIT;\n",
            "postgres",
        )
        .await;
        assert_eq!(
            scalar(&dst, "SELECT count(*) FROM kinds WHERE txt = 'temp=7'").await,
            "1"
        );

        // 首错即停；事务里已执行但未提交的语句随连接关闭回滚。
        let out = source(
            &dst,
            &split_script(
                "BEGIN;\n\
                 INSERT INTO kinds (txt) VALUES ('should-rollback');\n\
                 INSERT INTO no_such_table (x) VALUES (1);\n\
                 COMMIT;\n",
                "postgres",
            ),
            &CancellationToken::new(),
            |_, _| {},
        )
        .await
        .unwrap();
        let failure = out.failure.as_ref().expect("第 3 条应失败");
        assert_eq!((failure.index, failure.line), (2, 3));
        assert!(
            failure.message.contains("no_such_table"),
            "{}",
            failure.message
        );
        assert_eq!(out.executed, 2);
        assert_eq!(
            scalar(
                &dst,
                "SELECT count(*) FROM kinds WHERE txt = 'should-rollback'"
            )
            .await,
            "0",
            "失败时未提交的事务应回滚"
        );

        // PG 完整 DDL（UNIQUE / CHECK / 独立索引 / 外键 / 表列注释 / 自定义 schema）+ 多表导出：
        // 故意把二级视图、一级视图和带外键的子表排在父表前面，验证导入全新空库与覆盖重导都成功。
        run_ok(
            &src,
            "CREATE SCHEMA app;
            CREATE TABLE app.items (
                id serial PRIMARY KEY,
                sku text NOT NULL UNIQUE
            );
            COMMENT ON TABLE app.items IS '自定义 schema 商品表';
            INSERT INTO app.items (sku) VALUES ('SKU-1'), ('SKU-2');
            CREATE TABLE pg_users (
                id serial PRIMARY KEY,
                email text NOT NULL UNIQUE,
                age int CHECK (age >= 0)
            );
            COMMENT ON TABLE pg_users IS '用户''主表''';
            COMMENT ON COLUMN pg_users.email IS '唯一邮箱';
            CREATE INDEX idx_pg_users_age ON pg_users (age);
            CREATE TABLE pg_orders (
                id serial PRIMARY KEY,
                user_id int NOT NULL REFERENCES pg_users(id) ON DELETE CASCADE,
                amount numeric(10, 2) NOT NULL CHECK (amount > 0)
            );
            CREATE INDEX idx_pg_orders_uid ON pg_orders (user_id);
            CREATE VIEW v_pg_orders AS
                SELECT o.id, u.email, o.amount FROM pg_orders o JOIN pg_users u ON u.id = o.user_id;
            CREATE VIEW a_pg_top AS
                SELECT email, sum(amount) AS total FROM v_pg_orders GROUP BY email;
            INSERT INTO pg_users (email, age) VALUES ('a@x.com', 20), ('b@x.com', 30);
            INSERT INTO pg_orders (user_id, amount) VALUES (1, 12.50), (2, 99.00);",
            "postgres",
        )
        .await;
        let multi_dump = dir.join("multi_pg.sql");
        let multi_spec = ExportSpec {
            tables: Some(vec![
                "public.a_pg_top".into(),
                "public.v_pg_orders".into(),
                "public.pg_orders".into(),
                "public.pg_users".into(),
                "app.items".into(),
            ]),
            with_ddl: true,
            drop_table: true,
            with_data: true,
            ..Default::default()
        };
        let multi_summary = export_to_file(
            &src,
            "s",
            &multi_spec,
            multi_dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(multi_summary.rows, 6);
        let multi_text = std::fs::read_to_string(&multi_dump).unwrap();
        assert!(
            multi_text.contains("CREATE SCHEMA IF NOT EXISTS \"app\";"),
            "{multi_text}"
        );
        assert!(multi_text.contains("\"email\" text NOT NULL"), "{multi_text}");
        assert!(multi_text.contains("UNIQUE (email)"), "{multi_text}");
        assert!(multi_text.contains("CHECK (age >= 0)"), "{multi_text}");
        assert!(
            multi_text.contains("CREATE INDEX idx_pg_users_age"),
            "{multi_text}"
        );
        assert!(
            multi_text.contains("COMMENT ON TABLE \"public\".\"pg_users\" IS '用户''主表''';"),
            "{multi_text}"
        );
        assert!(
            multi_text.contains("COMMENT ON COLUMN \"public\".\"pg_users\".\"email\" IS '唯一邮箱';"),
            "{multi_text}"
        );
        assert!(
            multi_text.contains("ADD CONSTRAINT \"pg_orders_user_id_fkey\" FOREIGN KEY"),
            "{multi_text}"
        );
        assert!(
            multi_text.find("CREATE VIEW \"public\".\"v_pg_orders\"").unwrap()
                < multi_text.find("CREATE VIEW \"public\".\"a_pg_top\"").unwrap(),
            "二级视图必须排在被依赖视图后面:\n{multi_text}"
        );
        // 首次导入（目标库无自定义 schema 与旧表）与二次覆盖导入（已有带外键与二级视图的旧表）均应成功。
        run_ok(&dst, &multi_text, "postgres").await;
        run_ok(&dst, &multi_text, "postgres").await;
        assert_eq!(scalar(&dst, "SELECT count(*) FROM a_pg_top").await, "2");
        assert_eq!(scalar(&dst, "SELECT count(*) FROM app.items").await, "2");
        assert_eq!(
            scalar(
                &dst,
                "SELECT count(*) FROM pg_indexes WHERE tablename = 'pg_users' AND indexname = 'idx_pg_users_age'"
            )
            .await,
            "1"
        );
        assert_eq!(
            scalar(
                &dst,
                "SELECT obj_description('public.pg_users'::regclass, 'pg_class')"
            )
            .await,
            "用户'主表'"
        );
        // 校验外键、UNIQUE、CHECK 和 NOT NULL 约束在目标库真正生效。
        assert!(
            dst.execute(
                "INSERT INTO pg_orders (user_id, amount) VALUES (999, 1.00)",
                1
            )
            .await
            .is_err(),
            "外键约束应在目标库生效"
        );
        assert!(
            dst.execute(
                "INSERT INTO pg_users (email, age) VALUES ('a@x.com', 18)",
                1
            )
            .await
            .is_err(),
            "UNIQUE 约束应在目标库生效"
        );
        assert!(
            dst.execute(
                "INSERT INTO pg_users (email, age) VALUES ('c@x.com', -5)",
                1
            )
            .await
            .is_err(),
            "CHECK 约束应在目标库生效"
        );
        assert!(
            dst.execute("INSERT INTO pg_users (email, age) VALUES (NULL, 18)", 1)
                .await
                .is_err(),
            "NOT NULL 约束应在目标库生效"
        );
        // 仅数据多表导出自动跳过视图；dropTable = false 不写 DROP TABLE 且对已有表导入报错而不覆盖。
        let data_only_dump = dir.join("multi_pg_data.sql");
        let s_data = export_to_file(
            &src,
            "s",
            &ExportSpec {
                tables: Some(vec!["public.a_pg_top".into(), "app.items".into()]),
                with_ddl: false,
                with_data: true,
                ..Default::default()
            },
            data_only_dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(s_data.rows, 2);
        let s_data_txt = std::fs::read_to_string(&data_only_dump).unwrap();
        assert!(s_data_txt.contains("已跳过视图"), "{s_data_txt}");
        assert!(!s_data_txt.contains("INSERT INTO \"a_pg_top\""), "{s_data_txt}");

        let no_drop_dump = dir.join("no_drop_pg.sql");
        export_to_file(
            &src,
            "s",
            &ExportSpec {
                table: Some("app.items".into()),
                with_ddl: true,
                drop_table: false,
                with_data: false,
                ..Default::default()
            },
            no_drop_dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        let no_drop_txt = std::fs::read_to_string(&no_drop_dump).unwrap();
        assert!(!no_drop_txt.contains("DROP TABLE"), "{no_drop_txt}");
        let no_drop_out = source(
            &dst,
            &split_script(&no_drop_txt, "postgres"),
            &CancellationToken::new(),
            |_, _| {},
        )
        .await
        .unwrap();
        assert!(no_drop_out.failure.is_some(), "无 DROP 导入已有表应报错不覆盖");
        assert_eq!(scalar(&dst, "SELECT count(*) FROM app.items").await, "2");

        // 物化视图（含索引与注释）+ 自引用外键单表导出 + table_ddl() 完整输出。
        run_ok(
            &src,
            "CREATE TABLE pg_tree (
                id int PRIMARY KEY,
                parent_id int REFERENCES pg_tree(id)
            );
            INSERT INTO pg_tree VALUES (1, NULL), (2, 1);
            CREATE MATERIALIZED VIEW mv_pg_orders AS
                SELECT email, total FROM a_pg_top;
            CREATE INDEX idx_mv_email ON mv_pg_orders (email);
            COMMENT ON MATERIALIZED VIEW mv_pg_orders IS '订单汇总物化视图';",
            "postgres",
        )
        .await;
        let full_ddl_str = src.table_ddl(None, "public.pg_users").await.unwrap();
        assert!(full_ddl_str.contains("\"email\" text NOT NULL"), "{full_ddl_str}");
        assert!(full_ddl_str.contains("CREATE INDEX idx_pg_users_age"), "{full_ddl_str}");
        assert!(full_ddl_str.contains("COMMENT ON TABLE"), "{full_ddl_str}");
        let tree_ddl_str = src.table_ddl(None, "public.pg_tree").await.unwrap();
        assert!(tree_ddl_str.contains("FOREIGN KEY (parent_id) REFERENCES pg_tree(id)"), "{tree_ddl_str}");

        let mv_dump = dir.join("mv_and_tree.sql");
        export_to_file(
            &src,
            "s",
            &ExportSpec {
                tables: Some(vec!["public.mv_pg_orders".into(), "public.pg_tree".into()]),
                with_ddl: true,
                drop_table: true,
                with_data: true,
                ..Default::default()
            },
            mv_dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        let mv_txt = std::fs::read_to_string(&mv_dump).unwrap();
        assert!(mv_txt.contains("DROP MATERIALIZED VIEW IF EXISTS \"mv_pg_orders\";"), "{mv_txt}");
        assert!(mv_txt.contains("CREATE MATERIALIZED VIEW \"public\".\"mv_pg_orders\" AS"), "{mv_txt}");
        assert!(mv_txt.contains("CREATE INDEX idx_mv_email"), "{mv_txt}");
        assert!(mv_txt.contains("COMMENT ON MATERIALIZED VIEW \"public\".\"mv_pg_orders\""), "{mv_txt}");
        run_ok(&dst, &mv_txt, "postgres").await;
        run_ok(&dst, &mv_txt, "postgres").await;
        assert_eq!(scalar(&dst, "SELECT count(*) FROM mv_pg_orders").await, "2");
        assert_eq!(scalar(&dst, "SELECT count(*) FROM pg_tree").await, "2");
        assert!(
            dst.execute("INSERT INTO pg_tree VALUES (3, 999)", 1)
                .await
                .is_err(),
            "自引用外键应在目标库生效"
        );

        // 脚本改过的会话设置不泄漏回连接池。
        run_ok(&dst, "SET standard_conforming_strings = off;\n", "postgres").await;
        assert_eq!(scalar(&dst, "SHOW standard_conforming_strings").await, "on");

        src.close().await;
        dst.close().await;
        for db in ["xt_export_src", "xt_export_dst"] {
            admin
                .execute(&format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"), 1)
                .await
                .unwrap();
        }
        admin.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// MySQL 8：各种列类型（含 BIT / JSON / ENUM / SET / 零日期 / BLOB）导出 → 导入后
    /// 逐字节一致；文件头尾的会话设置（SQL_MODE / 外键检查）生效且不泄漏；脚本里的
    /// USE 同步到连接；首错即停。
    #[tokio::test]
    #[ignore = "需要真实的 MySQL：设置 XT_TEST_MYSQL_URL 后运行"]
    async fn sqlfile_real_mysql_round_trip() {
        let url = std::env::var("XT_TEST_MYSQL_URL")
            .expect("设置 XT_TEST_MYSQL_URL=mysql://user:pass@host:port");
        let dir =
            std::env::temp_dir().join(format!("xterm-sqlfile-mysql-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let admin = open_mysql(&url, None).await;
        for db in ["xt_export_src", "xt_export_dst"] {
            admin
                .execute(&format!("DROP DATABASE IF EXISTS {db}"), 1)
                .await
                .unwrap();
            admin
                .execute(&format!("CREATE DATABASE {db} CHARACTER SET utf8mb4"), 1)
                .await
                .unwrap();
        }
        admin.close().await;
        let src = open_mysql(&url, Some("xt_export_src")).await;
        let dst = open_mysql(&url, Some("xt_export_dst")).await;

        src.execute(
            r#"CREATE TABLE kinds (
                id   INT AUTO_INCREMENT PRIMARY KEY,
                ti   TINYINT,
                tiu  TINYINT UNSIGNED,
                si   SMALLINT,
                bi   BIGINT,
                biu  BIGINT UNSIGNED,
                f    FLOAT,
                d    DOUBLE,
                dec1 DECIMAL(12,3),
                bt   BIT(10),
                y    YEAR,
                c    CHAR(5),
                vc   VARCHAR(40),
                t    TEXT,
                vb   VARBINARY(16),
                bl   BLOB,
                bin  BINARY(4),
                j    JSON,
                e    ENUM('x','y','z'),
                st   SET('a','b','c'),
                dt   DATETIME(3),
                ts   TIMESTAMP NULL DEFAULT NULL,
                da   DATE,
                tm   TIME,
                zdt  DATETIME
            ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"#,
            1,
        )
        .await
        .unwrap();
        // 零日期要非严格模式才能写进源表。连接池归还连接是异步的，连续两条查询未必
        // 落在同一条连接上（SET 在一条上生效、INSERT 却新建另一条），所以 SET 和
        // INSERT 放进同一个脚本——source 在同一条独占连接上执行。
        run_ok(
            &src,
            // 字符串字面量按 MySQL 规则转义：'' 是单引号、\\ 是反斜杠、\n 是换行。
            r#"SET SESSION sql_mode = '';
               INSERT INTO kinds
               (ti, tiu, si, bi, biu, f, d, dec1, bt, y, c, vc, t, vb, bl, bin, j, e, st, dt, ts, da, tm, zdt)
               VALUES
               (-128, 255, -32768, -9223372036854775808, 18446744073709551615, 1.5, -0.25, 123456.789,
                b'1010101010', 2026, 'ab', 'it''s "q" \\ b\nx', '中文é', 0x00FF10, x'', 0x41424344,
                '{"a": 1, "b": [true, null]}', 'y', 'a,c', '2026-12-02 10:20:30.123', NULL,
                '2026-01-31', '838:59:59', '0000-00-00 00:00:00'),
               (NULL, NULL, NULL, NULL, NULL, 1e30, -1.7976931348623157e308, -0.0005,
                b'0000000000', NULL, '', '', '', NULL, NULL, NULL, NULL, NULL, NULL,
                '1000-01-01 00:00:00', '1970-01-01 00:00:01', '1000-01-01', '-838:59:59', NULL);
               "#,
            "mysql",
        )
        .await;

        let cmp_sql = "SELECT * FROM kinds ORDER BY id";
        let before = data_dump_text(&src, cmp_sql, "kinds", &dir, "cmp_src.sql").await;
        let (text, _, summary) = export_and_import(
            &src,
            &dst,
            "xt_export_src.kinds",
            "mysql",
            &dir,
            "dump_kinds.sql",
        )
        .await;
        assert_eq!(summary.rows, 2);
        assert!(
            text.contains("DROP TABLE IF EXISTS `kinds`;\nCREATE TABLE `kinds` ("),
            "{text}"
        );
        assert!(text.contains("SET NAMES utf8mb4;"), "{text}");
        assert!(text.contains("INSERT INTO `kinds` (`id`, `ti`,"), "{text}");
        assert!(text.contains("0x00ff10"), "BLOB 按十六进制写出：{text}");
        // BIT(10) 的 b'1010101010' 在文本协议下是两个字节的原始值（0x02aa）。
        assert!(text.contains("0x02aa"), "BIT 按字节写出：{text}");
        // MySQL 字面量：单引号 → \'、反斜杠 → \\、换行 → \n（双引号原样）。
        assert!(text.contains(r#"'it\'s "q" \\ b\nx'"#), "{text}");
        let after = data_dump_text(&dst, cmp_sql, "kinds", &dir, "cmp_dst.sql").await;
        assert_eq!(before, after, "导入后的数据与源库不一致");

        // 数据量：多行 INSERT 分批。递归 CTE 默认上限 1000 层，调大和 INSERT 放在
        // 同一个脚本里（同一条连接）。
        run_ok(
            &src,
            "SET SESSION cte_max_recursion_depth = 5000;\n\
             INSERT INTO kinds (vc, dec1) SELECT CONCAT('row-', g), g * 0.5 FROM (\
               WITH RECURSIVE s(g) AS (SELECT 1 UNION ALL SELECT g + 1 FROM s WHERE g < 2500)\
               SELECT g FROM s) t;\n",
            "mysql",
        )
        .await;
        let before = data_dump_text(&src, cmp_sql, "kinds", &dir, "cmp_src.sql").await;
        let (text, n_stmts, summary) = export_and_import(
            &src,
            &dst,
            "xt_export_src.kinds",
            "mysql",
            &dir,
            "dump_kinds.sql",
        )
        .await;
        assert_eq!(summary.rows, 2502);
        let batches = text.matches("INSERT INTO `kinds`").count();
        assert_eq!(batches, 6, "2502 行按每 500 行一条语句应切成 6 条");
        assert!(n_stmts > batches);
        let after = data_dump_text(&dst, cmp_sql, "kinds", &dir, "cmp_dst.sql").await;
        assert_eq!(before, after);

        // 文件头尾的会话设置：导入期间外键检查关闭（子表先于父表写入也能成功），
        // 结束后恢复——之后从连接池取到的连接外键检查是开着的。
        run_ok(
            &dst,
            "CREATE TABLE parent (id INT PRIMARY KEY);\n\
             CREATE TABLE child (id INT PRIMARY KEY, pid INT,\
                 CONSTRAINT fk_child_parent FOREIGN KEY (pid) REFERENCES parent (id));\n\
             SET @XT_FK_CHECKS = @@SESSION.FOREIGN_KEY_CHECKS, SESSION FOREIGN_KEY_CHECKS = 0;\n\
             INSERT INTO child VALUES (1, 99);\n\
             INSERT INTO parent VALUES (99);\n\
             SET SESSION FOREIGN_KEY_CHECKS = @XT_FK_CHECKS;\n",
            "mysql",
        )
        .await;
        let leak = dst
            .execute("SELECT @@SESSION.foreign_key_checks, @@SESSION.sql_mode", 1)
            .await
            .unwrap();
        assert_eq!(leak.rows[0][0], "1", "外键检查不应保持关闭");
        assert_ne!(
            leak.rows[0][1], "NO_AUTO_VALUE_ON_ZERO",
            "SQL_MODE 不应被脚本的设置改掉"
        );
        let refused = dst.execute("INSERT INTO child VALUES (2, 100)", 1).await;
        assert!(refused.is_err(), "外键检查恢复后，引用不存在的父行应被拒绝");

        // mysqldump 风格的文件：带版本号的可执行注释（/*!40101 … */）、LOCK TABLES、
        // ALTER TABLE DISABLE / ENABLE KEYS 在同一条连接上顺序执行。
        let mysqldump_style = r#"/*!40101 SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT */;
/*!40103 SET @OLD_TIME_ZONE=@@TIME_ZONE */;
/*!40103 SET TIME_ZONE='+00:00' */;
DROP TABLE IF EXISTS `md`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `md` (
  `id` int NOT NULL,
  `v` varchar(10) DEFAULT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
LOCK TABLES `md` WRITE;
/*!40000 ALTER TABLE `md` DISABLE KEYS */;
INSERT INTO `md` VALUES (1,'a'),(2,'b');
/*!40000 ALTER TABLE `md` ENABLE KEYS */;
UNLOCK TABLES;
/*!40103 SET TIME_ZONE=@OLD_TIME_ZONE */;
"#;
        let stmts = split_script(mysqldump_style, "mysql");
        // 可执行注释整体保留在语句里（服务端会执行其中的内容），不是被当成普通注释丢掉。
        assert_eq!(
            stmts.len(),
            13,
            "{:#?}",
            stmts.iter().map(|s| &s.sql).collect::<Vec<_>>()
        );
        assert!(
            stmts
                .iter()
                .any(|s| s.sql.contains("SET TIME_ZONE='+00:00'")),
            "可执行注释里的语句要保留：{:#?}",
            stmts.iter().map(|s| &s.sql).collect::<Vec<_>>()
        );
        let out = run_ok(&dst, mysqldump_style, "mysql").await;
        assert_eq!(out.executed, stmts.len());
        assert_eq!(scalar(&dst, "SELECT count(*) FROM md").await, "2");

        // 视图：SHOW CREATE 给的是 CREATE … VIEW … AS，带着 DEFINER 账号——去掉它
        //（没有 SUPER 权限的账号导入会失败）；视图只导定义，不导数据。
        src.execute("CREATE VIEW v_kinds AS SELECT id, vc FROM kinds", 1)
            .await
            .unwrap();
        let dump = dir.join("view.sql");
        let spec = ExportSpec {
            table: Some("xt_export_src.v_kinds".into()),
            with_ddl: true,
            with_data: true,
            ..Default::default()
        };
        let summary = export_to_file(
            &src,
            "s",
            &spec,
            dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(
            (summary.rows, summary.object.as_str()),
            (0, "视图 `xt_export_src`.`v_kinds`")
        );
        let text = std::fs::read_to_string(&dump).unwrap();
        assert!(
            text.contains("DROP VIEW IF EXISTS `v_kinds`;") && text.contains("VIEW `v_kinds` AS"),
            "{text}"
        );
        assert!(!text.contains("DEFINER="), "{text}");
        assert!(!text.contains("INSERT INTO"), "{text}");
        export_and_import(
            &src,
            &dst,
            "xt_export_src.v_kinds",
            "mysql",
            &dir,
            "dump_view.sql",
        )
        .await;
        assert_eq!(
            scalar(&dst, "SELECT count(*) FROM v_kinds").await,
            scalar(&src, "SELECT count(*) FROM v_kinds").await
        );

        // 查询模式：一条查询的结果导出成 INSERT（insertInto 指定目标表），导入到
        // 目标库里事先建好的表。
        dst.execute(
            "CREATE TABLE copy_t (id INT PRIMARY KEY, vc VARCHAR(40))",
            1,
        )
        .await
        .unwrap();
        let dump = dir.join("query.sql");
        let spec = ExportSpec {
            sql: Some("SELECT id, vc FROM kinds WHERE id <= 2 ORDER BY id".into()),
            insert_into: Some("copy_t".into()),
            with_ddl: false,
            with_data: true,
            ..Default::default()
        };
        let summary = export_to_file(
            &src,
            "s",
            &spec,
            dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(summary.rows, 2);
        let file = read_sql_script(dump.to_str().unwrap()).unwrap();
        assert!(
            !file.text.contains("CREATE TABLE") && !file.text.contains("DROP TABLE"),
            "{}",
            file.text
        );
        run_ok(&dst, &file.text, "mysql").await;
        assert_eq!(scalar(&dst, "SELECT count(*) FROM copy_t").await, "2");
        assert_eq!(
            scalar(&dst, "SELECT vc FROM copy_t WHERE id = 1").await,
            scalar(&src, "SELECT vc FROM kinds WHERE id = 1").await
        );

        // 仅结构：没有会话设置也没有数据；导入后是一张空表（AUTO_INCREMENT 回到表定义里的值）。
        let dump = dir.join("schema.sql");
        let spec = ExportSpec {
            table: Some("xt_export_dst.copy_t".into()),
            with_ddl: true,
            with_data: false,
            ..Default::default()
        };
        let summary = export_to_file(
            &src,
            "s",
            &spec,
            dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(summary.rows, 0);
        let text = std::fs::read_to_string(&dump).unwrap();
        assert!(text.contains("CREATE TABLE `copy_t` ("), "{text}");
        assert!(
            !text.contains("INSERT INTO") && !text.contains("SET NAMES"),
            "{text}"
        );
        run_ok(&dst, &text, "mysql").await;
        assert_eq!(scalar(&dst, "SELECT count(*) FROM copy_t").await, "0");

        // 空表：导出 → 导入不报错，自增从 1 开始。
        src.execute(
            "CREATE TABLE empty_t (id INT AUTO_INCREMENT PRIMARY KEY, v TEXT)",
            1,
        )
        .await
        .unwrap();
        export_and_import(
            &src,
            &dst,
            "xt_export_src.empty_t",
            "mysql",
            &dir,
            "dump_empty.sql",
        )
        .await;
        dst.execute("INSERT INTO empty_t (v) VALUES ('first')", 1)
            .await
            .unwrap();
        assert_eq!(scalar(&dst, "SELECT id FROM empty_t").await, "1");

        // 执行中途取消：已执行的不回滚，后续语句不再执行。
        let before: i64 = scalar(&dst, "SELECT count(*) FROM kinds")
            .await
            .trim()
            .parse()
            .unwrap();
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let out = source(
            &dst,
            &split_script(
                "INSERT INTO kinds (vc) VALUES ('c1');\n\
                 INSERT INTO kinds (vc) VALUES ('c2');\n\
                 INSERT INTO kinds (vc) VALUES ('c3');\n\
                 INSERT INTO kinds (vc) VALUES ('c4');\n",
                "mysql",
            ),
            &cancel,
            move |done, _| {
                if done == 2 {
                    trigger.cancel();
                }
            },
        )
        .await
        .unwrap();
        assert!(out.cancelled && out.failure.is_none(), "{out:?}");
        assert_eq!(out.executed, 2);
        let after: i64 = scalar(&dst, "SELECT count(*) FROM kinds")
            .await
            .trim()
            .parse()
            .unwrap();
        assert_eq!(after, before + 2, "取消前的两条已生效，之后的不执行");

        // 导出中途取消：读库任务被中止（独占连接随之关闭，服务端的慢查询终止），
        // 不完整的文件被删除，并且立刻返回——而不是等这条 200 × 50ms ≈ 10 秒的查询跑完。
        let slow = dir.join("slow.sql");
        let spec = ExportSpec {
            sql: Some(
                "SELECT g AS id, SLEEP(0.05) AS s FROM (\
                 WITH RECURSIVE s(g) AS (SELECT 1 UNION ALL SELECT g + 1 FROM s WHERE g < 200)\
                 SELECT g FROM s) t"
                    .into(),
            ),
            insert_into: Some("slow_t".into()),
            with_ddl: false,
            with_data: true,
            ..Default::default()
        };
        // 取消由外部触发（产品里是用户点「停止」→ 令牌）：消费循环每 200ms 轮询一次
        // 令牌，不依赖行到达——PG 的小行是等查询结束才一次性刷出的，不能靠进度回调。
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            trigger.cancel();
        });
        let started = std::time::Instant::now();
        let err = export_to_file(&src, "s", &spec, slow.to_str().unwrap(), &cancel, |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("取消"), "{err}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(6),
            "取消后应很快返回：{:?}",
            started.elapsed()
        );
        assert!(!slow.exists(), "不完整的文件应被删除");
        assert_eq!(scalar(&src, "SELECT 1").await, "1");

        // MySQL 多表 + 跨表外键 + 二级视图依赖 + 覆盖重导 + 仅数据跳过视图 + dropTable=false。
        run_ok(
            &src,
            "CREATE TABLE m_users (id INT AUTO_INCREMENT PRIMARY KEY, email VARCHAR(64) NOT NULL UNIQUE) ENGINE=InnoDB;
             CREATE TABLE m_orders (
                 id INT AUTO_INCREMENT PRIMARY KEY,
                 user_id INT NOT NULL,
                 amount DECIMAL(10, 2) NOT NULL,
                 CONSTRAINT fk_m_orders_user FOREIGN KEY (user_id) REFERENCES m_users(id)
             ) ENGINE=InnoDB;
             CREATE VIEW v_m_orders AS
                 SELECT o.id, u.email, o.amount FROM m_orders o JOIN m_users u ON u.id = o.user_id;
             CREATE VIEW a_m_top AS
                 SELECT email, SUM(amount) AS total FROM v_m_orders GROUP BY email;
             INSERT INTO m_users (email) VALUES ('a@x.com'), ('b@x.com');
             INSERT INTO m_orders (user_id, amount) VALUES (1, 10.00), (2, 25.50);",
            "mysql",
        )
        .await;
        let m_multi_dump = dir.join("multi_mysql.sql");
        let m_summary = export_to_file(
            &src,
            "s",
            &ExportSpec {
                tables: Some(vec![
                    "xt_export_src.a_m_top".into(),
                    "xt_export_src.v_m_orders".into(),
                    "xt_export_src.m_orders".into(),
                    "xt_export_src.m_users".into(),
                ]),
                with_ddl: true,
                drop_table: true,
                with_data: true,
                ..Default::default()
            },
            m_multi_dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(m_summary.rows, 4);
        let m_text = std::fs::read_to_string(&m_multi_dump).unwrap();
        assert!(
            m_text.find("VIEW `v_m_orders`").unwrap() < m_text.find("VIEW `a_m_top`").unwrap(),
            "二级视图必须排在被依赖视图之后:\n{m_text}"
        );
        // 切回 xt_export_dst，测试首次导入与二次覆盖导入。
        run_ok(&dst, "USE xt_export_dst;\n", "mysql").await;
        run_ok(&dst, &m_text, "mysql").await;
        run_ok(&dst, &m_text, "mysql").await;
        assert_eq!(scalar(&dst, "SELECT count(*) FROM a_m_top").await, "2");

        // 仅数据多表导出：自动跳过视图。
        let m_data_dump = dir.join("multi_mysql_data.sql");
        let m_data_sum = export_to_file(
            &src,
            "s",
            &ExportSpec {
                tables: Some(vec![
                    "xt_export_src.a_m_top".into(),
                    "xt_export_src.m_users".into(),
                ]),
                with_ddl: false,
                with_data: true,
                ..Default::default()
            },
            m_data_dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(m_data_sum.rows, 2);
        let m_data_txt = std::fs::read_to_string(&m_data_dump).unwrap();
        assert!(m_data_txt.contains("已跳过视图"), "{m_data_txt}");
        assert!(!m_data_txt.contains("INSERT INTO `a_m_top`"), "{m_data_txt}");

        // dropTable = false：不写 DROP TABLE，对已有表导入报错而不覆盖旧数据。
        let m_nodrop = dir.join("nodrop_mysql.sql");
        export_to_file(
            &src,
            "s",
            &ExportSpec {
                table: Some("xt_export_src.m_users".into()),
                with_ddl: true,
                drop_table: false,
                with_data: false,
                ..Default::default()
            },
            m_nodrop.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        let m_nodrop_txt = std::fs::read_to_string(&m_nodrop).unwrap();
        assert!(!m_nodrop_txt.contains("DROP TABLE"), "{m_nodrop_txt}");
        let nd_out = source(
            &dst,
            &split_script(&m_nodrop_txt, "mysql"),
            &CancellationToken::new(),
            |_, _| {},
        )
        .await
        .unwrap();
        assert!(nd_out.failure.is_some(), "无 DROP 导入已有表应报错而不覆盖");

        // 整库 list_tables 导出（模拟 MCP allTables=true 与控制台库节点全选）→ 导入全新空库。
        let all_names = src.list_tables(Some("xt_export_src")).await.unwrap();
        assert!(all_names.len() >= 6, "整库应含多个表和视图：{all_names:?}");
        let all_dump = dir.join("all_mysql.sql");
        export_to_file(
            &src,
            "s",
            &ExportSpec {
                tables: Some(all_names),
                with_ddl: true,
                drop_table: true,
                with_data: true,
                ..Default::default()
            },
            all_dump.to_str().unwrap(),
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        let all_txt = std::fs::read_to_string(&all_dump).unwrap();
        let admin_fresh = open_mysql(&url, None).await;
        admin_fresh
            .execute("DROP DATABASE IF EXISTS xt_export_all", 1)
            .await
            .unwrap();
        admin_fresh
            .execute("CREATE DATABASE xt_export_all CHARACTER SET utf8mb4", 1)
            .await
            .unwrap();
        let fresh = open_mysql(&url, Some("xt_export_all")).await;
        run_ok(&fresh, &all_txt, "mysql").await;
        assert_eq!(scalar(&fresh, "SELECT count(*) FROM a_m_top").await, "2");
        assert_eq!(scalar(&fresh, "SELECT count(*) FROM kinds").await, scalar(&src, "SELECT count(*) FROM kinds").await);
        fresh.close().await;
        admin_fresh
            .execute("DROP DATABASE IF EXISTS xt_export_all", 1)
            .await
            .unwrap();
        admin_fresh.close().await;

        // 脚本里的 USE：在这条连接上切库，并同步到连接句柄（之后的查询跟到新库）。
        assert_eq!(dst.current_db().as_deref(), Some("xt_export_dst"));
        run_ok(
            &dst,
            "USE xt_export_src;\nCREATE TABLE switched (id INT);\n",
            "mysql",
        )
        .await;
        assert_eq!(dst.current_db().as_deref(), Some("xt_export_src"));
        assert_eq!(
            scalar(&dst, "SELECT count(*) FROM information_schema.tables WHERE table_schema = 'xt_export_src' AND table_name = 'switched'").await,
            "1"
        );

        // 首错即停：之前的语句已生效，之后的不执行。
        let out = source(
            &dst,
            &split_script(
                "INSERT INTO switched VALUES (1);\n\
                 INSERT INTO no_such_table (x) VALUES (1);\n\
                 INSERT INTO switched VALUES (2);\n",
                "mysql",
            ),
            &CancellationToken::new(),
            |_, _| {},
        )
        .await
        .unwrap();
        let failure = out.failure.as_ref().expect("第 2 条应失败");
        assert_eq!((failure.index, failure.line), (1, 2));
        assert_eq!(out.executed, 1);
        assert_eq!(scalar(&dst, "SELECT count(*) FROM switched").await, "1");

        src.close().await;
        dst.close().await;
        let admin = open_mysql(&url, None).await;
        for db in ["xt_export_src", "xt_export_dst"] {
            admin
                .execute(&format!("DROP DATABASE IF EXISTS {db}"), 1)
                .await
                .unwrap();
        }
        admin.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
