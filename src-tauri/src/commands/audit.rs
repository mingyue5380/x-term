//! 日志审计命令：操作记录的查询 / 导出 / 清空，以及终端输出日志文件的浏览。
//!
//! 审计记录的写入见 [`crate::audit`]。终端输出日志是「设置 › 安全 › 日志审计」
//! 里开启后，由会话写出的文本文件 `logs/<会话名>_<yyyyMMdd-HHmmss>.log`
//! （见 [`crate::output_log`]），这里只读。

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use tauri::State;

use crate::audit;
use crate::error::AppResult;
use crate::state::AppState;
use crate::storage::audit_repo::{self, AuditEvent, AuditFilter};
use crate::storage::db::DbConn;

// ===========================================================================
// 操作记录
// ===========================================================================

/// 一页审计记录。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditPage {
    pub items: Vec<AuditEvent>,
    /// 满足过滤条件的总条数（不受游标影响）。
    pub total: i64,
    /// 是否还有更早的记录可翻。
    pub has_more: bool,
}

/// 查询审计记录（新→旧）。`filter.beforeId` 为翻页游标。
#[tauri::command]
pub async fn audit_list(filter: AuditFilter, state: State<'_, AppState>) -> AppResult<AuditPage> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> AppResult<AuditPage> {
        let conn = st.conn()?;
        let total = audit_repo::count(&conn, &filter)?;
        let items = audit_repo::list(&conn, &filter)?;
        // 本页最后一条之后是否还有更早的记录。
        let has_more = match items.last() {
            Some(last) => {
                let mut older = filter.clone();
                older.before_id = Some(last.id);
                older.limit = None;
                audit_repo::count(&conn, &older)? > 0
            }
            None => false,
        };
        Ok(AuditPage {
            items,
            total,
            has_more,
        })
    })
    .await
    .map_err(|e| crate::error::AppError::Storage(format!("审计查询任务失败: {}", e)))?
}

/// 最近出现过的操作对象（供筛选下拉）。
#[tauri::command]
pub async fn audit_targets(state: State<'_, AppState>) -> AppResult<Vec<String>> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> AppResult<Vec<String>> {
        let conn = st.conn()?;
        audit_repo::distinct_targets(&conn)
    })
    .await
    .map_err(|e| crate::error::AppError::Storage(format!("审计查询任务失败: {}", e)))?
}

/// 清空审计记录。`before` 为 `Some` 时只清空早于该时间（ISO-8601）的记录。
///
/// 清空这个动作本身会留下一条安全事件（只要安全分类还在记录）：审计记录被
/// 删掉而不留痕，审计就失去了意义。
#[tauri::command]
pub async fn audit_clear(before: Option<String>, state: State<'_, AppState>) -> AppResult<usize> {
    let st = state.inner().clone();
    let cutoff = before.clone();
    let removed = tauri::async_runtime::spawn_blocking(move || -> AppResult<usize> {
        let conn = st.conn()?;
        audit_repo::delete_before(&conn, cutoff.as_deref())
    })
    .await
    .map_err(|e| crate::error::AppError::Storage(format!("清空审计记录任务失败: {}", e)))??;
    audit::record(
        state.inner(),
        audit::Event {
            category: audit::category::SECURITY,
            source: "system".into(),
            action: "audit_clear".into(),
            target: "审计记录".into(),
            summary: match before.as_deref() {
                Some(b) => format!("清空早于 {b} 的审计记录（{removed} 条）"),
                None => format!("清空全部审计记录（{removed} 条）"),
            },
            detail: serde_json::json!({ "removed": removed, "before": before }),
            result: "ok",
            approval: None,
            duration_ms: None,
        },
    );
    Ok(removed)
}

/// 导出审计记录到文件（`fmt` 为 `json` 或 `csv`），返回导出条数。
///
/// 导出全部满足条件的记录（不分页）。CSV 带 UTF-8 BOM，Excel 直接打开不乱码。
#[tauri::command]
pub async fn audit_export(
    path: String,
    fmt: String,
    filter: AuditFilter,
    state: State<'_, AppState>,
) -> AppResult<usize> {
    let fmt = if fmt == "csv" {
        ExportFormat::Csv
    } else {
        ExportFormat::Json
    };
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> AppResult<usize> {
        let conn = st.conn()?;
        let file = std::fs::File::create(&path)?;
        let mut w = std::io::BufWriter::new(file);
        export_all(&conn, &filter, fmt, &mut w)
    })
    .await
    .map_err(|e| crate::error::AppError::Storage(format!("导出审计记录任务失败: {}", e)))?
}

#[derive(Clone, Copy, PartialEq)]
enum ExportFormat {
    Json,
    Csv,
}

const CSV_COLUMNS: [&str; 11] = [
    "id",
    "ts",
    "category",
    "source",
    "action",
    "target",
    "summary",
    "result",
    "approval",
    "duration_ms",
    "detail",
];

/// 按游标分批取出全部记录并写出（每批 1000 条，避免一次性载入内存）。
fn export_all<W: Write>(
    conn: &DbConn,
    filter: &AuditFilter,
    fmt: ExportFormat,
    w: &mut W,
) -> AppResult<usize> {
    let batch = audit_repo::MAX_PAGE_SIZE;
    match fmt {
        ExportFormat::Csv => {
            // BOM + 表头
            w.write_all("\u{FEFF}".as_bytes())?;
            w.write_all(csv_line(CSV_COLUMNS).as_bytes())?;
        }
        ExportFormat::Json => w.write_all(b"[")?,
    }
    let mut cursor = filter.clone();
    cursor.limit = Some(batch);
    let mut written = 0usize;
    loop {
        let items = audit_repo::list(conn, &cursor)?;
        let is_last = items.len() < batch as usize;
        for ev in &items {
            match fmt {
                ExportFormat::Csv => {
                    let detail = ev.detail.clone().unwrap_or_default();
                    w.write_all(
                        csv_line([
                            ev.id.to_string(),
                            ev.ts.clone(),
                            ev.category.clone(),
                            ev.source.clone(),
                            ev.action.clone(),
                            ev.target.clone(),
                            ev.summary.clone(),
                            ev.result.clone(),
                            ev.approval.clone().unwrap_or_default(),
                            ev.duration_ms.map(|d| d.to_string()).unwrap_or_default(),
                            detail,
                        ])
                        .as_bytes(),
                    )?;
                }
                ExportFormat::Json => {
                    if written > 0 {
                        w.write_all(b",")?;
                    }
                    serde_json::to_writer(&mut *w, ev)?;
                }
            }
            written += 1;
        }
        if is_last {
            break;
        }
        cursor.before_id = items.last().map(|e| e.id);
    }
    if fmt == ExportFormat::Json {
        w.write_all(b"]")?;
    }
    w.flush()?;
    Ok(written)
}

/// 一行 CSV（RFC 4180：含逗号 / 引号 / 换行的字段加引号，引号翻倍）。
///
/// 另外防公式注入：以 `=` `+` `-` `@` 或制表符开头的字段前面加一个单引号。
/// 审计里的命令、SQL、模型输出都是不可信内容，Excel 会把这样的单元格当公式
/// 执行（含 DDE 外链）；加单引号后按文本显示。
fn csv_line<I, S>(fields: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let line: Vec<String> = fields
        .into_iter()
        .map(|f| {
            let f = neutralize_formula(f.as_ref());
            if f.contains(',') || f.contains('"') || f.contains('\n') || f.contains('\r') {
                format!("\"{}\"", f.replace('"', "\"\""))
            } else {
                f
            }
        })
        .collect();
    let mut out = line.join(",");
    out.push_str("\r\n");
    out
}

/// 公式注入防护：首字符会被 Excel 当作公式起始时，在前面加一个单引号。
fn neutralize_formula(s: &str) -> String {
    match s.chars().next() {
        Some('=' | '+' | '-' | '@' | '\t' | '\r') => format!("'{s}"),
        _ => s.to_string(),
    }
}

// ===========================================================================
// 会话日志（终端输出日志文件）
// ===========================================================================

/// 单次读取日志的默认 / 最大字节数。
const LOG_READ_DEFAULT: u64 = 64 * 1024;
const LOG_READ_MAX: u64 = 1024 * 1024;

/// 一个日志文件（`logs/` 目录下）。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogFile {
    /// 文件名（也是读取时的标识）。
    pub name: String,
    pub size: u64,
    /// 最后写入时间（Unix 毫秒）。
    pub modified: Option<u64>,
    /// 会话名（从文件名解析；无法解析时为整个文件名）。
    pub session: String,
    /// 会话开始时间（本地时间 `yyyy-MM-dd HH:mm:ss`；无法解析时为空）。
    pub started_at: Option<String>,
}

/// 列出所有终端输出日志文件，按最后写入时间新→旧。
#[tauri::command]
pub async fn audit_log_files(state: State<'_, AppState>) -> AppResult<Vec<LogFile>> {
    let st = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> AppResult<Vec<LogFile>> {
        let dir = st.data_dir.join("logs");
        let mut out = Vec::new();
        // 目录不存在 = 还没有任何日志，返回空列表。
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => return Ok(out),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) if n.ends_with(".log") => n.to_string(),
                _ => continue,
            };
            let meta = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let (session, started_at) = parse_log_name(&name);
            out.push(LogFile {
                name,
                size: meta.len(),
                modified: system_time_ms(meta.modified().ok()),
                session,
                started_at,
            });
        }
        out.sort_by(|a, b| b.modified.cmp(&a.modified).then(b.name.cmp(&a.name)));
        Ok(out)
    })
    .await
    .map_err(|e| crate::error::AppError::Storage(format!("列日志文件任务失败: {}", e)))?
}

/// 日志文件的一段内容（见 [`audit_log_read`]）。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogChunk {
    pub name: String,
    /// 文件总大小（跟随最新内容时据此判断有没有新数据、文件是否被截短）。
    pub size: u64,
    /// `data` 在文件中的起始 / 结束偏移（按字节计）。两端都对齐到字符边界，
    /// 拼接必须用这两个值——`data` 是有损解码后的文本，字符数不等于字节数。
    pub offset: u64,
    pub end_offset: u64,
    pub data: String,
    /// 这一段是否从一行的开头起（文件开头，或已丢掉开头被切开的半行）。
    /// 为 false 时开头是半行：要么调用方要求保留（跟随最新），要么这一行比窗口还长。
    pub starts_at_line: bool,
    /// `offset` 之前是否还有内容。
    pub has_more_before: bool,
    /// `endOffset` 之后是否还有内容。
    pub has_more_after: bool,
}

/// 读取日志文件的一段，两端对齐到 UTF-8 字符边界，按需对齐到行首。
///
/// - 向后读（默认）：`offset` 为 `Some` 时从该偏移往后读；为 `None` 时读文件末尾
///   `length` 字节（刚打开时先看最新的输出）。
/// - 向前翻页（`backward = true`）：读 `offset` **之前**的 `length` 字节（`offset`
///   为当前已加载内容的起点）。
/// - 行首对齐：**首次读末尾**（没有 `offset`）与**向前翻页**会丢掉开头被切开的半行，
///   返回的内容从整行开始；带 `offset` 往后读（跟随最新）**不丢**——上一段末尾
///   那行可能还没写完，丢了就接不上。是否对齐由 [`LogChunk::starts_at_line`] 说明。
/// - 字符边界：窗口两端若切在多字节字符中间，残缺的那几个字节不返回，留到相邻
///   的那一段里读——否则一个中文字会被拆成两个替换符显示。
///
/// 对齐都在这里按字节做：前端拿到的偏移始终对应文件的精确位置，不需要（也没法
/// 从有损解码后的文本）反推字节数。
///
/// 只能读 `logs/` 目录下文件名以 `.log` 结尾的文件；`name` 不允许含路径分隔符。
#[tauri::command]
pub async fn audit_log_read(
    name: String,
    offset: Option<u64>,
    length: Option<u64>,
    backward: Option<bool>,
    state: State<'_, AppState>,
) -> AppResult<LogChunk> {
    let path = log_file_path(&state.data_dir, &name)?;
    let backward = backward.unwrap_or(false);
    let drop_leading_line = backward || offset.is_none();
    tauri::async_runtime::spawn_blocking(move || -> AppResult<LogChunk> {
        let file = std::fs::File::open(&path)?;
        read_log_chunk(file, name, offset, length, backward, drop_leading_line)
    })
    .await
    .map_err(|e| crate::error::AppError::Storage(format!("读取日志文件任务失败: {}", e)))?
}

/// [`audit_log_read`] 的主体（不依赖 Tauri，便于用临时文件测试）。
fn read_log_chunk(
    mut file: std::fs::File,
    name: String,
    offset: Option<u64>,
    length: Option<u64>,
    backward: bool,
    drop_leading_line: bool,
) -> AppResult<LogChunk> {
    let length = length.unwrap_or(LOG_READ_DEFAULT).clamp(1, LOG_READ_MAX);
    let size = file.metadata()?.len();
    let (start, end) = if backward {
        let end = offset.unwrap_or(size).min(size);
        (end.saturating_sub(length), end)
    } else {
        let start = offset.unwrap_or(size.saturating_sub(length)).min(size);
        (start, (start + length).min(size))
    };
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((end - start) as usize);
    file.take(end - start).read_to_end(&mut buf)?;

    // 字符边界：窗口开头若是某个字符的后半截、结尾若是没写完的半个字符，都留给相邻段。
    let char_head = if start > 0 { leading_partial_char(&buf) } else { 0 };
    let char_tail = trailing_partial_char(&buf);
    let body_end = buf.len().saturating_sub(char_tail).max(char_head);
    // 行首对齐：丢掉开头被切开的半行（到第一个换行符为止）。
    let mut head = char_head;
    let mut starts_at_line = start == 0;
    if drop_leading_line && start > 0 {
        if let Some(nl) = buf[head..body_end].iter().position(|&b| b == b'\n') {
            let after = head + nl + 1;
            // 换行符正好是窗口的最后一个字节：丢掉就什么都不剩（这一行比窗口还长，
            // 窗口里只有它的结尾）。这种情况不丢，原样返回并标注开头是半行。
            if after < body_end {
                head = after;
                starts_at_line = true;
            }
        }
    }
    let data = String::from_utf8_lossy(&buf[head..body_end]).into_owned();
    let offset = start + head as u64;
    Ok(LogChunk {
        name,
        size,
        offset,
        end_offset: end - char_tail as u64,
        data,
        starts_at_line,
        has_more_before: offset > 0,
        has_more_after: (end - char_tail as u64) < size,
    })
}

/// 窗口开头残缺的字符有几个字节：即开头的续字节（`10xxxxxx`，某个多字节字符的后半截）。
/// 最多 3 个（UTF-8 一个字符最多 4 字节，首字节占 1 个）。
fn leading_partial_char(buf: &[u8]) -> usize {
    buf.iter()
        .take(3)
        .take_while(|&&b| b & 0xC0 == 0x80)
        .count()
}

/// 窗口结尾没写完的字符有几个字节（没有则为 0）。
///
/// 从末尾向前找这个字符的首字节：途中经过的是续字节，找到首字节后按它的前缀
/// 得知字符总长，已有的字节数不够就是残缺。末尾 4 个字节全是续字节属于非法序列，
/// 不处理（原样交给有损解码）。
fn trailing_partial_char(buf: &[u8]) -> usize {
    let n = buf.len();
    for back in 1..=4.min(n) {
        let b = buf[n - back];
        if b & 0xC0 == 0x80 {
            continue;
        }
        let need = match b {
            0xF0..=0xF4 => 4,
            0xE0..=0xEF => 3,
            0xC2..=0xDF => 2,
            _ => 1,
        };
        return if back < need { back } else { 0 };
    }
    0
}

/// 校验日志文件名并返回它的完整路径（限定在 `logs/` 目录内）。
fn log_file_path(data_dir: &Path, name: &str) -> AppResult<PathBuf> {
    let valid = !name.is_empty()
        && name.ends_with(".log")
        && !name.contains('/')
        && !name.contains('\\');
    if !valid {
        return Err(crate::error::AppError::InvalidInput(format!(
            "非法的日志文件名: {name}"
        )));
    }
    Ok(data_dir.join("logs").join(name))
}

fn system_time_ms(t: Option<std::time::SystemTime>) -> Option<u64> {
    t.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())
}

/// 解析日志文件名 `<会话名>_<yyyyMMdd-HHmmss>[_<序号>].log` → (会话名, 开始时间)。
///
/// 从右往左看：最后一段若是纯数字，是同秒冲突的序号；再往前一段应是时间戳；
/// 更前面的部分（可含 `_`）是会话名。时间戳解析不出时整体当会话名、时间为空。
fn parse_log_name(name: &str) -> (String, Option<String>) {
    let stem = name.strip_suffix(".log").unwrap_or(name);
    let parts: Vec<&str> = stem.split('_').collect();
    let n = parts.len();
    let stamp_idx = if n >= 3 && is_digits(parts[n - 1]) {
        n - 2
    } else if n >= 2 {
        n - 1
    } else {
        return (stem.to_string(), None);
    };
    let started = chrono::NaiveDateTime::parse_from_str(parts[stamp_idx], "%Y%m%d-%H%M%S")
        .ok()
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string());
    match started {
        Some(started) => (parts[..stamp_idx].join("_"), Some(started)),
        None => (stem.to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 导出：内存库写入 3 条后分别按 JSON / CSV 导出，核对条数与内容。
    #[test]
    fn export_writes_all_rows_in_json_and_csv() {
        use crate::storage::audit_repo::NewAuditEvent;
        let pool = r2d2::Pool::builder()
            .max_size(1)
            .build(r2d2_sqlite::SqliteConnectionManager::memory())
            .unwrap();
        let conn = pool.get().unwrap();
        crate::storage::db::run_migrations(&conn).unwrap();
        for i in 0..3 {
            audit_repo::insert(
                &conn,
                &NewAuditEvent {
                    category: "terminal".into(),
                    source: "terminal".into(),
                    action: "exec".into(),
                    target: "host".into(),
                    summary: format!("echo {i}, \"quoted\""),
                    detail: None,
                    result: "ok".into(),
                    approval: None,
                    duration_ms: None,
                },
            )
            .unwrap();
        }
        let f = AuditFilter::default();

        let mut json_out = Vec::new();
        assert_eq!(export_all(&conn, &f, ExportFormat::Json, &mut json_out).unwrap(), 3);
        let parsed: Vec<serde_json::Value> = serde_json::from_slice(&json_out).unwrap();
        assert_eq!(parsed.len(), 3);

        let mut csv_out = Vec::new();
        assert_eq!(export_all(&conn, &f, ExportFormat::Csv, &mut csv_out).unwrap(), 3);
        // BOM + 表头 + 3 行数据
        let text = String::from_utf8(csv_out).unwrap();
        assert!(text.starts_with('\u{FEFF}'));
        assert_eq!(text.lines().count(), 4);
        assert!(text.contains("\"echo 0, \"\"quoted\"\"\""));
    }

    #[test]
    fn parse_log_name_handles_underscores_in_session_name() {
        let (session, started) = parse_log_name("web_prod_01_20261125-093015.log");
        assert_eq!(session, "web_prod_01");
        assert_eq!(started.as_deref(), Some("2026-11-25 09:30:15"));
    }

    /// 同秒冲突的序号后缀不算进时间戳。
    #[test]
    fn parse_log_name_skips_conflict_suffix() {
        let (session, started) = parse_log_name("db_20261125-093015_2.log");
        assert_eq!(session, "db");
        assert_eq!(started.as_deref(), Some("2026-11-25 09:30:15"));
    }

    /// 时间戳段不合法 / 段数不够：整体当会话名，时间为空。
    #[test]
    fn parse_log_name_falls_back_when_unparseable() {
        assert_eq!(parse_log_name("notes.log"), ("notes".to_string(), None));
        assert_eq!(parse_log_name("a_b_c.log"), ("a_b_c".to_string(), None));
        // 会话名以数字结尾但后面没有时间戳
        assert_eq!(parse_log_name("host_123.log"), ("host_123".to_string(), None));
    }

    #[test]
    fn csv_line_quotes_and_doubles() {
        assert_eq!(csv_line(["a", "b,c"]), "a,\"b,c\"\r\n");
        assert_eq!(csv_line(["say \"hi\""]), "\"say \"\"hi\"\"\"\r\n");
        assert_eq!(csv_line(["x\ny"]), "\"x\ny\"\r\n");
        assert_eq!(csv_line(["plain", ""]), "plain,\r\n");
    }

    /// 公式注入防护：会被 Excel 当公式执行的开头字符前加单引号，其余原样。
    #[test]
    fn csv_line_neutralizes_formula_injection() {
        assert_eq!(csv_line(["=1+1"]), "'=1+1\r\n");
        assert_eq!(csv_line(["@SUM(A1)"]), "'@SUM(A1)\r\n");
        assert_eq!(csv_line(["+cmd|' /C calc'!A0"]), "'+cmd|' /C calc'!A0\r\n");
        assert_eq!(csv_line(["-2"]), "'-2\r\n");
        assert_eq!(csv_line(["\t=1"]), "'\t=1\r\n");
        // 不在开头的等号、普通的以字母 / 数字 / 空格开头的内容不受影响。
        assert_eq!(csv_line(["a=b", "ls -la", "  x"]), "a=b,ls -la,  x\r\n");
        // 加引号的字段同样先做处理。
        assert_eq!(csv_line(["=1,2"]), "\"'=1,2\"\r\n");
    }

    /// 文件名不能带出 logs/ 目录。
    #[test]
    fn log_file_path_rejects_traversal() {
        let dir = Path::new("/data");
        assert!(log_file_path(dir, "web_20261125-093015.log").is_ok());
        assert!(log_file_path(dir, "../xterm.db").is_err());
        assert!(log_file_path(dir, "sub/dir.log").is_err());
        assert!(log_file_path(dir, "a\\b.log").is_err());
        assert!(log_file_path(dir, "").is_err());
        assert!(log_file_path(dir, "settings.json").is_err());
    }

    /// 在临时目录里写一个日志文件并打开，返回 (文件, 路径)。
    fn temp_log(content: &str) -> (std::fs::File, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "xterm-audit-test-{}-{}.log",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, content).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        (file, path)
    }

    /// 读末尾：丢掉开头被切开的半行，内容从整行开始，偏移按字节精确给出。
    ///
    /// "line1\n" 0..6、"line2\n" 6..12、"line3\n" 12..18；末尾 8 字节从 10 读到
    /// "2\nline3\n"，丢掉半行 "2\n" 后从 12 起。
    #[test]
    fn tail_read_starts_at_line_boundary() {
        let (file, path) = temp_log("line1\nline2\nline3\n");
        let chunk = read_log_chunk(file, "t.log".into(), None, Some(8), false, true).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(chunk.data, "line3\n");
        assert_eq!((chunk.offset, chunk.end_offset, chunk.size), (12, 18, 18));
        assert!(chunk.starts_at_line);
        assert!(chunk.has_more_before);
        assert!(!chunk.has_more_after);
    }

    /// 跟随最新（带偏移往后读）不丢半行：上一段末尾那行可能还没写完，丢了就接不上。
    #[test]
    fn forward_read_keeps_partial_line_for_follow() {
        let (file, path) = temp_log("line1\nline2\nline3\n");
        let chunk = read_log_chunk(file, "t.log".into(), Some(12), Some(4), false, false).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(chunk.data, "line");
        assert_eq!((chunk.offset, chunk.end_offset), (12, 16));
        assert!(!chunk.starts_at_line);
        assert!(chunk.has_more_after);
    }

    /// 从末尾一路往前翻页：每段都从整行开始、与前一段按偏移严丝合缝，拼出完整原文。
    #[test]
    fn backward_paging_reassembles_content() {
        let content = "line1\nline2\nline3\nline4\n";
        let (file, path) = temp_log(content);
        let first = read_log_chunk(file, "t.log".into(), None, Some(8), false, true).unwrap();
        assert_eq!(first.data, "line4\n");
        let mut joined = first.data;
        let mut cursor = first.offset;
        for _ in 0..10 {
            let f = std::fs::File::open(&path).unwrap();
            let chunk = read_log_chunk(f, "t.log".into(), Some(cursor), Some(7), true, true).unwrap();
            assert_eq!(chunk.end_offset, cursor, "新一段必须正好接在已加载内容之前");
            assert!(chunk.starts_at_line);
            joined = format!("{}{}", chunk.data, joined);
            if !chunk.has_more_before {
                break;
            }
            cursor = chunk.offset;
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(joined, content);
    }

    /// 窗口切在多字节字符中间：残缺的半个字符留给相邻段，拼接后不出现替换符。
    ///
    /// "ab你\ncd" 的字节是 a b E4 BD A0 \n c d（"你" 占 2..5）。
    #[test]
    fn multibyte_char_split_across_windows_is_not_broken() {
        let (file, path) = temp_log("ab你\ncd");
        let first = read_log_chunk(file, "t.log".into(), Some(0), Some(4), false, false).unwrap();
        let f = std::fs::File::open(&path).unwrap();
        let second = read_log_chunk(f, "t.log".into(), Some(first.end_offset), Some(4), false, false).unwrap();
        std::fs::remove_file(&path).unwrap();
        // 第一个窗口只读到 "你" 的前两个字节：不返回，结束偏移停在字符边界。
        assert_eq!(first.data, "ab");
        assert_eq!(first.end_offset, 2);
        // 下一段从字符边界接着读，"你" 完整。
        assert_eq!(second.data, "你\n");
        assert_eq!((second.offset, second.end_offset), (2, 6));
        assert_eq!(format!("{}{}", first.data, second.data), "ab你\n");
    }

    /// 窗口开头落在某个字符的后半截：这几个续字节丢掉，偏移相应后移。
    #[test]
    fn leading_partial_char_is_dropped() {
        let (file, path) = temp_log("ab你\ncd");
        // 从 3 开始读 4 个字节：BD A0 \n c（窗口到 "c" 为止，不含 "d"）。
        let chunk = read_log_chunk(file, "t.log".into(), Some(3), Some(4), false, false).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(chunk.data, "\nc");
        assert_eq!((chunk.offset, chunk.end_offset), (5, 7));
    }

    /// 读末尾时窗口开头既是半个字符又是半行：两样都丢。
    #[test]
    fn tail_read_drops_partial_char_and_partial_line() {
        let (file, path) = temp_log("ab你\ncd");
        let chunk = read_log_chunk(file, "t.log".into(), None, Some(4), false, true).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(chunk.data, "cd");
        assert_eq!((chunk.offset, chunk.end_offset), (6, 8));
        assert!(chunk.starts_at_line);
    }

    /// 一整行比窗口还长：找不到换行符就没法对齐到行首，原样返回并如实标注。
    #[test]
    fn overlong_line_window_is_returned_unaligned() {
        let content = format!("head\n{}", "y".repeat(100));
        let (file, path) = temp_log(&content);
        let chunk = read_log_chunk(file, "t.log".into(), None, Some(10), false, true).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(chunk.data, "y".repeat(10));
        assert!(!chunk.starts_at_line);
        assert_eq!(chunk.offset, 95);
        assert!(chunk.has_more_before);
    }

    /// 换行符正好是窗口的最后一个字节：丢掉半行就什么都不剩了，这时原样返回。
    #[test]
    fn window_of_only_a_line_ending_is_not_emptied() {
        // 13 个 y + 换行 = 14 字节；末尾 10 字节是 9 个 y + 换行。
        let content = format!("{}\n", "y".repeat(13));
        let (file, path) = temp_log(&content);
        let chunk = read_log_chunk(file, "t.log".into(), None, Some(10), false, true).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(chunk.data, format!("{}\n", "y".repeat(9)));
        assert!(!chunk.starts_at_line);
        assert_eq!((chunk.offset, chunk.end_offset), (4, 14));
    }

    /// 中文等多字节内容原样保留；偏移越过文件末尾时得到空段。
    #[test]
    fn whole_multibyte_file_and_offset_beyond_eof() {
        let content = "开始部署\n服务已启动 ✓\n";
        let (file, path) = temp_log(content);
        let whole = read_log_chunk(file, "t.log".into(), None, Some(LOG_READ_MAX), false, true).unwrap();
        let f = std::fs::File::open(&path).unwrap();
        let beyond = read_log_chunk(f, "t.log".into(), Some(9999), Some(16), false, false).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(whole.data, content);
        assert_eq!((whole.offset, whole.end_offset), (0, content.len() as u64));
        assert_eq!(beyond.data, "");
        assert_eq!((beyond.offset, beyond.end_offset), (content.len() as u64, content.len() as u64));
    }

    /// 空文件：任何读法都得到空段，且前后都没有更多内容。
    #[test]
    fn empty_file_yields_empty_chunk() {
        let (file, path) = temp_log("");
        let chunk = read_log_chunk(file, "t.log".into(), None, None, false, true).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(chunk.data, "");
        assert_eq!((chunk.offset, chunk.end_offset, chunk.size), (0, 0, 0));
        assert!(!chunk.has_more_before && !chunk.has_more_after);
    }
}
