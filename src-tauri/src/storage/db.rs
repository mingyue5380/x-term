//! SQLite 数据库连接池与迁移。
//!
//! 使用 `r2d2` + `r2d2_sqlite` 在应用启动时建立连接池，所有命令处理器通过
//! `&DbConn`（即 `PooledConnection<SqliteConnectionManager>`）访问数据库。
//!
//! 连接初始化时启用：
//! - WAL 模式：提高并发读写性能；
//! - `busy_timeout = 5000ms`：在锁竞争时短暂等待而非立即报错。

use std::path::Path;

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::Connection;

use crate::error::AppResult;

/// SQLite 连接池类型别名。
pub type DbPool = Pool<SqliteConnectionManager>;

/// 从池中取出的连接（`&mut Connection` 的来源）。
pub type DbConn = r2d2::PooledConnection<SqliteConnectionManager>;

/// 数据库文件名。
const DB_FILENAME: &str = "xterm.db";

/// 初始化数据库连接池。
///
/// 在 `app_data_dir` 下创建/打开 `xterm.db`，对每个新连接执行 PRAGMA 设置
/// （WAL、busy_timeout），并运行一次数据库迁移（建表）。
///
/// # 参数
/// - `app_data_dir`: 应用数据目录（由 [`crate::storage::json_store::app_data_dir`] 提供）。
///
/// # 返回
/// 配置好的连接池。
pub fn init_pool(app_data_dir: &Path) -> AppResult<DbPool> {
    // 确保目录存在。
    std::fs::create_dir_all(app_data_dir)?;

    let db_path = app_data_dir.join(DB_FILENAME);
    let manager = SqliteConnectionManager::file(&db_path).with_init(|c| {
        // 每个新连接都执行 PRAGMA。
        c.execute_batch(
            "PRAGMA journal_mode = WAL;\
             PRAGMA synchronous = NORMAL;\
             PRAGMA busy_timeout = 5000;\
             PRAGMA foreign_keys = ON;",
        )
    });

    let pool = Pool::builder()
        // 池容量与获取等待上限显式配置：r2d2 默认 connection_timeout = 30s，
        // 池耗尽（并发命令/AI/MCP 各持连接）时主线程上的同步命令会阻塞半分钟，
        // 表现为整个 UI 冻结；快速失败 + 明确报错体验远好于长时间冻结。
        .max_size(10)
        .connection_timeout(std::time::Duration::from_secs(5))
        .build(manager)
        .map_err(|e| crate::error::AppError::Storage(format!("无法建立数据库连接池: {}", e)))?;

    // 对首个连接运行迁移。
    {
        let conn = pool
            .get()
            .map_err(|e| crate::error::AppError::Storage(format!("无法获取数据库连接: {}", e)))?;
        run_migrations(&conn)?;
    }

    Ok(pool)
}

/// 运行数据库迁移（建表）。
///
/// 所有 `CREATE TABLE IF NOT EXISTS`，可重复执行。
pub fn run_migrations(conn: &Connection) -> AppResult<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS sessions (
            id              TEXT PRIMARY KEY,
            name            TEXT NOT NULL,
            group_id        TEXT,
            host            TEXT NOT NULL,
            port            INTEGER NOT NULL,
            username        TEXT NOT NULL,
            auth_type       TEXT NOT NULL,
            credential_id   TEXT,
            key_path        TEXT,
            jump_session_id TEXT,
            startup_script  TEXT,
            tags            TEXT,
            color           TEXT,
            sort_order      INTEGER NOT NULL DEFAULT 0,
            created_at      TEXT NOT NULL,
            updated_at      TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS groups (
            id          TEXT PRIMARY KEY,
            name        TEXT NOT NULL,
            parent_id   TEXT,
            sort_order  INTEGER NOT NULL DEFAULT 0,
            created_at  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS credentials (
            id          TEXT PRIMARY KEY,
            name        TEXT NOT NULL,
            enc_data    TEXT NOT NULL,
            created_at  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS history (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id  TEXT NOT NULL,
            command     TEXT NOT NULL,
            exit_code   INTEGER,
            run_at      TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_history_session ON history(session_id);
        CREATE INDEX IF NOT EXISTS idx_history_run_at ON history(run_at);
        -- command 索引：add_history_dedup 每次回车执行 DELETE ... WHERE command = ?，
        -- 无索引时全表扫描，随历史积累线性变慢（每次回车都卡一拍）。
        CREATE INDEX IF NOT EXISTS idx_history_command ON history(command);

        CREATE TABLE IF NOT EXISTS forward_rules (
            id              TEXT PRIMARY KEY,
            name            TEXT NOT NULL,
            session_id      TEXT NOT NULL,
            kind            TEXT NOT NULL,
            local_host      TEXT NOT NULL,
            local_port      INTEGER NOT NULL,
            remote_host     TEXT NOT NULL,
            remote_port     INTEGER NOT NULL,
            auto_start      INTEGER NOT NULL DEFAULT 0,
            created_at      TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS logs (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            level       TEXT NOT NULL,
            message     TEXT NOT NULL,
            created_at  TEXT NOT NULL
        );

        -- 日志审计事件（只追加的操作流水，见 crate::audit）。只在本机留存：
        -- 不进加密备份，也不随配置同步。ts 为 UTC ISO-8601，可按字符串比较。
        CREATE TABLE IF NOT EXISTS audit_events (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            ts          TEXT NOT NULL,
            category    TEXT NOT NULL,
            source      TEXT NOT NULL,
            action      TEXT NOT NULL,
            target      TEXT NOT NULL,
            summary     TEXT NOT NULL,
            detail      TEXT,
            result      TEXT NOT NULL,
            approval    TEXT,
            duration_ms INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_audit_events_ts ON audit_events(ts);
        CREATE INDEX IF NOT EXISTS idx_audit_events_category_ts
            ON audit_events(category, ts);

        CREATE TABLE IF NOT EXISTS db_profiles (
            id                      TEXT PRIMARY KEY,
            name                    TEXT NOT NULL,
            kind                    TEXT NOT NULL,
            host                    TEXT NOT NULL,
            port                    INTEGER NOT NULL,
            username                TEXT NOT NULL,
            default_database        TEXT,
            credential_id           TEXT,
            ssh_session_config_id   TEXT,
            group_id                TEXT,
            created_at              TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS db_groups (
            id          TEXT PRIMARY KEY,
            name        TEXT NOT NULL,
            parent_id   TEXT,
            sort_order  INTEGER NOT NULL DEFAULT 0,
            created_at  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS desktops (
            id          TEXT PRIMARY KEY,
            name        TEXT NOT NULL,
            protocol    TEXT NOT NULL,
            host        TEXT NOT NULL,
            port        INTEGER NOT NULL,
            username    TEXT,
            credential_id TEXT,
            sort_order  INTEGER NOT NULL DEFAULT 0,
            created_at  TEXT NOT NULL,
            updated_at  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS desktop_groups (
            id          TEXT PRIMARY KEY,
            name        TEXT NOT NULL,
            parent_id   TEXT,
            sort_order  INTEGER NOT NULL DEFAULT 0,
            created_at  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS totp_secrets (
            id          TEXT PRIMARY KEY,
            issuer      TEXT NOT NULL,
            account     TEXT NOT NULL,
            -- 加密后的 secret blob（base64 编码的 EncryptedBlob，与 credentials 同机制）。
            enc_secret  TEXT NOT NULL,
            algorithm   TEXT NOT NULL DEFAULT 'SHA1',
            digits      INTEGER NOT NULL DEFAULT 6,
            period      INTEGER NOT NULL DEFAULT 30,
            sort_order  INTEGER NOT NULL DEFAULT 0,
            created_at  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS file_accounts (
            id            TEXT PRIMARY KEY,
            name          TEXT NOT NULL,
            kind          TEXT NOT NULL DEFAULT 's3',
            endpoint      TEXT NOT NULL,
            region        TEXT NOT NULL DEFAULT '',
            bucket        TEXT NOT NULL DEFAULT '',
            credential_id TEXT,
            path_style    INTEGER NOT NULL DEFAULT 1,
            host          TEXT NOT NULL DEFAULT '',
            port          INTEGER NOT NULL DEFAULT 0,
            base_path     TEXT NOT NULL DEFAULT '',
            username      TEXT NOT NULL DEFAULT '',
            options       TEXT NOT NULL DEFAULT '{}',
            sort_order    INTEGER NOT NULL DEFAULT 0,
            created_at    TEXT NOT NULL,
            updated_at    TEXT NOT NULL
        );
        ",
    )?;

    // --- 幂等列迁移 ---
    // SQLite 不支持 ALTER TABLE ... ADD COLUMN IF NOT EXISTS，用 pragma_table_info 计数守卫。
    // 给 sessions 加 protocol 列（ssh/telnet/rdp/vnc），默认 ssh（兼容已有数据）。
    add_column_if_missing(conn, "sessions", "protocol", "TEXT NOT NULL DEFAULT 'ssh'")?;
    // 给 credentials 加 kind 列（password/private_key_text），避免列表时解密每个 blob。
    add_column_if_missing(
        conn,
        "credentials",
        "kind",
        "TEXT NOT NULL DEFAULT 'password'",
    )?;
    // 给 sessions 加 space_id 列：会话所属空间（"local" 或 JumpServer 空间 id）。
    add_column_if_missing(
        conn,
        "sessions",
        "space_id",
        "TEXT NOT NULL DEFAULT 'local'",
    )?;
    // 给 db_profiles 加 group_id 列：数据库连接所属分组。
    add_column_if_missing(conn, "db_profiles", "group_id", "TEXT")?;
    // 给 file_accounts 加 path_style 列（true=path-style 默认，false=virtual-hosted）。
    add_column_if_missing(
        conn,
        "file_accounts",
        "path_style",
        "INTEGER NOT NULL DEFAULT 1",
    )?;
    // 文件账号多协议字段（FTP/FTPS/SMB/NFS）；旧数据取默认值，S3 逻辑不受影响。
    add_column_if_missing(conn, "file_accounts", "host", "TEXT NOT NULL DEFAULT ''")?;
    add_column_if_missing(conn, "file_accounts", "port", "INTEGER NOT NULL DEFAULT 0")?;
    add_column_if_missing(conn, "file_accounts", "base_path", "TEXT NOT NULL DEFAULT ''")?;
    add_column_if_missing(conn, "file_accounts", "username", "TEXT NOT NULL DEFAULT ''")?;
    add_column_if_missing(conn, "file_accounts", "options", "TEXT NOT NULL DEFAULT '{}'")?;
    // 给 desktops 加 group_id 列：桌面连接所属分组（NULL = 未分组）。
    add_column_if_missing(conn, "desktops", "group_id", "TEXT")?;
    // 给 desktops 加 desktop_size 列：上次使用的 RDP 分辨率（"宽x高"，NULL = 未记忆）。
    add_column_if_missing(conn, "desktops", "desktop_size", "TEXT")?;

    Ok(())
}

/// 幂等加列：用 pragma_table_info 检查列是否已存在，不存在则 ALTER TABLE ADD COLUMN。
///
/// 多开场景下两个进程可能同时启动且都读到「列不存在」，随后两个 ALTER 只有
/// 一个成功，另一个报 duplicate column name——列实际已就位，视为成功。
fn add_column_if_missing(
    conn: &Connection,
    table: &str,
    column: &str,
    type_def: &str,
) -> AppResult<()> {
    let sql = format!(
        "SELECT COUNT(*) FROM pragma_table_info('{}') WHERE name='{}'",
        table, column
    );
    let exists: i64 = conn.query_row(&sql, [], |r| r.get(0))?;
    if exists == 0 {
        let alter = format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, type_def);
        match conn.execute(&alter, []) {
            Ok(_) => log::info!("[db] 已添加列: {}.{}", table, column),
            Err(e) if e.to_string().contains("duplicate column name") => {
                log::info!("[db] 列 {}.{} 已由并行实例添加", table, column)
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// 从查询结果读取端口列。越界（> 65535 或负数）报错，而不是 `as u16` 静默截断
/// （截断会把 70000 变成 4464，连到错误的端口）。
///
/// 所有存端口的表（SSH 会话、端口转发规则、DB profile、桌面连接）共用这一处；
/// 端口在写入时已由 serde 的 `u16` 校验过，走到这里越界只可能是库文件被外部改过。
pub fn port_col(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<u16> {
    let v: i64 = row.get(idx)?;
    u16::try_from(v).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Integer,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("端口号超出 0-65535: {}", v),
            )),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归（多开）：两个实例并发启动迁移时，都读到「列不存在」后各执行一次
    /// ALTER，其中一个会收到 duplicate column name 错误——该错误必须被容忍，
    /// 否则后启动的实例直接启动失败。用单连接手工触发同一错误，锁死 rusqlite
    /// 错误文本与匹配分支的一致性（rusqlite/SQLite 升级改变措辞时此测试会红）。
    #[test]
    fn add_column_tolerates_duplicate_column_error() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (a INTEGER);").unwrap();

        // 1. 正常路径：首次加列成功。
        add_column_if_missing(&conn, "t", "b", "TEXT NOT NULL DEFAULT 'x'").unwrap();

        // 2. 锁死错误文本：真实 ALTER 重复加列产生的 rusqlite 错误 Display
        //    必须包含 add_column_if_missing 匹配的子串。
        let err = conn
            .execute("ALTER TABLE t ADD COLUMN b TEXT NOT NULL DEFAULT 'x'", [])
            .unwrap_err();
        assert!(
            err.to_string().contains("duplicate column name"),
            "rusqlite 错误文本变化，匹配分支将失效: {err}"
        );

        // 3. 列已存在路径：pragma_table_info 计数 > 0，直接跳过，成功。
        add_column_if_missing(&conn, "t", "b", "TEXT NOT NULL DEFAULT 'x'").unwrap();
    }

    /// #37：端口列越界必须报错。以前 DB profile 与桌面连接用 `i64 as u16`，
    /// 70000 会被静默读成 4464。
    #[test]
    fn port_col_rejects_out_of_range_instead_of_truncating() {
        let conn = Connection::open_in_memory().unwrap();
        let read = |literal: &str| {
            conn.query_row(&format!("SELECT {literal}"), [], |r| port_col(r, 0))
                .map_err(|e| e.to_string())
        };

        assert_eq!(read("3306").unwrap(), 3306);
        assert_eq!(read("0").unwrap(), 0);
        assert_eq!(read("65535").unwrap(), 65535);
        for bad in ["65536", "70000", "-1"] {
            let err = read(bad).unwrap_err();
            assert!(err.contains("端口号超出 0-65535"), "{bad}: {err}");
        }
    }
}
