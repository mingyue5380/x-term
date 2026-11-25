//! SQL 脚本按语句切分（字节级状态机）。
//!
//! 服务"运行 SQL 脚本"能力：把整段脚本切成 `Vec<ScriptStatement>`（语句文本
//! + 1-based 起始行号），逐条执行、失败时按行号定位。
//!
//! 方言支持分三处：
//! - PostgreSQL dollar-quoting（`$tag$ ... $tag$`，函数体常见）；
//! - SQL Server `GO`（行首整词，大小写不敏感）；
//! - MySQL `DELIMITER`（存储过程体合并为一条语句）。
//!
//! 通用规则：
//! - 单/双/反引号字符串：字面量内的分号不切分；`\` 转义（反引号内不转义，
//!   符合 MySQL 语义）；双写引号 = 转义引号；
//! - 行注释：`--`（MySQL 要求后跟空白）、`#`（仅 MySQL）；块注释
//!   `/* ... */`：不进入语句文本（行号照计）。

/// 一条切分出的语句。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptStatement {
    /// 语句文本（已去注释、首尾空白；不含结尾分隔符）。
    pub sql: String,
    /// 语句首字符所在行号（1-based，以原始脚本计）。
    pub line: u32,
}

/// SQL 方言（决定额外切分规则）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlDialect {
    /// MySQL 系（含 MariaDB）：支持 DELIMITER，反引号字符串内不转义。
    MySql,
    /// PostgreSQL 系：支持 dollar-quoting。
    Postgres,
    /// SQL Server：支持行首 GO 批分隔符。
    SqlServer,
    /// SQLite：通用规则（同 MySQL，无 DELIMITER 需求但无害）。
    Sqlite,
}

impl SqlDialect {
    fn from_kind(kind: &str) -> Self {
        match kind {
            "postgres" => Self::Postgres,
            "sqlserver" => Self::SqlServer,
            "sqlite" => Self::Sqlite,
            _ => Self::MySql,
        }
    }
}

/// 切分一段 SQL 脚本。空语句自动跳过。
pub fn split_sql_script(script: &str, kind: &str) -> Vec<ScriptStatement> {
    let dialect = SqlDialect::from_kind(kind);
    split_inner(script, dialect)
}

// ===========================================================================
// 词法扫描：全项目唯一的 SQL 词法器
// ===========================================================================
//
// 语句切分（本文件）、只读 / 模式闸门的首关键字判定、副作用检测的结构归一
// （`ai::tools`）都建立在 [`next_span`] 这一个函数上。历史上这三处各写了一套，
// 规则已经漂移：首关键字判定不认引号（字面量里的 `--`、`#` 被当注释吞掉），
// 语句切分不认 MySQL 的可执行注释（`/*! … */` 的内容被丢掉）。

/// 词法扫描选项：随方言而异的几条规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanOpts {
    /// `'…'` / `"…"` 里的 `\` 是否是转义（MySQL 默认模式；`NO_BACKSLASH_ESCAPES`
    /// 下不是）。反引号里任何方言都不转义。
    pub backslash_escape: bool,
    /// `#` 是否起行注释（MySQL）。PostgreSQL 里 `#` 是运算符。
    pub hash_comment: bool,
    /// `--` 之后必须是空白才算注释（MySQL / SQLite）；否则 `--` 恒为注释。
    pub dash_dash_needs_space: bool,
    /// 是否识别 `$tag$ … $tag$`（PostgreSQL 美元引号）。
    pub dollar_quote: bool,
}

/// 从 `i` 开始的一个词法片段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Span {
    /// 普通代码：一个完整的 UTF-8 字符。
    Code(usize),
    /// 引号串（`'…'` / `"…"` / `` `…` ``）；未闭合时一直到输入结尾。
    Quoted(usize),
    /// 美元引号串（`$tag$ … $tag$`）。`closed = false` 表示没找到结束分隔符，
    /// 此时 `len` 是到输入结尾的长度——调用方决定是并入字面量还是当普通字符。
    DollarQuoted { len: usize, closed: bool },
    /// 注释，`len` 是整个注释的长度。`executable_opener` 为 `Some(开头标记长度)`
    /// 时是 MySQL / MariaDB 的可执行注释（`/*! … */`、`/*M! … */`）：内容会被
    /// 服务端真实执行，调用方可以只跳过开头标记、把里面的内容当代码继续扫描。
    Comment {
        len: usize,
        executable_opener: Option<usize>,
    },
}

impl SqlDialect {
    /// 该方言下的词法规则。
    fn scan_opts(self) -> ScanOpts {
        let mysql = self == SqlDialect::MySql;
        ScanOpts {
            backslash_escape: mysql,
            hash_comment: mysql,
            dash_dash_needs_space: mysql,
            dollar_quote: self == SqlDialect::Postgres,
        }
    }
}

/// 词法器：从 `i` 开始的片段是什么、有多长。
///
/// `i` 必须落在字符边界上（ [`Span::Code`] 按 [`char_len`] 推进即可保证）。
/// 不认任何上下文之外的语义：MySQL 的 `DELIMITER`、SQL Server 的 `GO` 属于
/// 语句切分的概念，由切分器自己处理。
pub(crate) fn next_span(bytes: &[u8], i: usize, opts: ScanOpts) -> Span {
    match bytes[i] {
        quote @ (b'\'' | b'"' | b'`') => {
            Span::Quoted(quoted_len(bytes, i, opts.backslash_escape && quote != b'`'))
        }
        b'$' if opts.dollar_quote => match dollar_quote_span(bytes, i) {
            Some((len, closed)) => Span::DollarQuoted { len, closed },
            None => Span::Code(1),
        },
        // `--` 行注释：要求后跟空白时不把 `SELECT 3--1` 里的减法当注释。
        b'-' if bytes.get(i + 1) == Some(&b'-') && dash_is_comment(bytes, i, opts) => {
            Span::Comment {
                len: line_comment_len(bytes, i),
                executable_opener: None,
            }
        }
        b'#' if opts.hash_comment => Span::Comment {
            len: line_comment_len(bytes, i),
            executable_opener: None,
        },
        b'/' if bytes.get(i + 1) == Some(&b'*') => {
            let opener = if bytes.get(i + 2) == Some(&b'!') {
                Some(3)
            } else if bytes.get(i + 2) == Some(&b'M') && bytes.get(i + 3) == Some(&b'!') {
                Some(4)
            } else {
                None
            };
            Span::Comment {
                len: block_comment_len(bytes, i),
                executable_opener: opener,
            }
        }
        _ => Span::Code(char_len(bytes, i)),
    }
}

/// `Span` 的字节长度。
pub(crate) fn span_len(span: Span) -> usize {
    match span {
        Span::Code(len) | Span::Quoted(len) => len,
        Span::DollarQuoted { len, .. } => len,
        Span::Comment { len, .. } => len,
    }
}

fn dash_is_comment(bytes: &[u8], i: usize, opts: ScanOpts) -> bool {
    !opts.dash_dash_needs_space
        || match bytes.get(i + 2) {
            // 行尾 / 输入结束也算注释。
            None => true,
            Some(&c) => c.is_ascii_whitespace(),
        }
}

/// 引号串的长度（含两端引号；未闭合时到输入结尾）。
fn quoted_len(bytes: &[u8], start: usize, backslash_escape: bool) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && backslash_escape && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            // 双写引号 = 转义。
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return i + 1 - start;
        }
        i += char_len(bytes, i);
    }
    bytes.len() - start
}

/// `$tag$ … $tag$`：返回 `(整段长度, 是否找到结束分隔符)`。`$$` 与 `$tag$` 都合法，
/// tag 允许字母/数字/下划线且不以数字开头（`$1$` 是参数占位，不是美元引号）。
fn dollar_quote_span(bytes: &[u8], start: usize) -> Option<(usize, bool)> {
    let mut j = start + 1;
    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
        j += 1;
    }
    if bytes.get(j) != Some(&b'$') || (j > start + 1 && bytes[start + 1].is_ascii_digit()) {
        return None;
    }
    let delim_len = j - start + 1;
    let delim = &bytes[start..start + delim_len];
    let mut k = start + delim_len;
    while k + delim_len <= bytes.len() {
        if &bytes[k..k + delim_len] == delim {
            return Some((k + delim_len - start, true));
        }
        k += 1;
    }
    Some((bytes.len() - start, false))
}

/// 行注释的长度（到行尾，不含换行符）。
fn line_comment_len(bytes: &[u8], start: usize) -> usize {
    bytes[start..]
        .iter()
        .position(|&c| c == b'\n')
        .unwrap_or(bytes.len() - start)
}

/// 块注释的长度（含 `/*` 与 `*/`；未闭合时到输入结尾）。
fn block_comment_len(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 2;
    while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
        i += 1;
    }
    (i + 2).min(bytes.len()) - start
}

/// 从 `idx` 解码一个完整 UTF-8 字符，返回 `(字符, 字节宽度)`。
///
/// 调用方必须按返回的**宽度**推进游标——逐字节推进会把多字节字符（中文）
/// 的续字节喂给本函数，产生 U+FFFD 乱码。
/// `idx` 落在字符中间或非法序列时返回 `(U+FFFD, 1)`（与输入损坏程度一致）。
fn decode_char(bytes: &[u8], idx: usize) -> (char, usize) {
    let max = (idx + 4).min(bytes.len());
    for end in (idx + 1)..=max {
        if let Ok(s) = std::str::from_utf8(&bytes[idx..end]) {
            if let Some(c) = s.chars().next() {
                return (c, end - idx);
            }
        }
    }
    (char::REPLACEMENT_CHARACTER, 1)
}

fn char_len(bytes: &[u8], idx: usize) -> usize {
    decode_char(bytes, idx).1
}

/// `bytes[from..to)` 里的换行符个数。
fn count_newlines(bytes: &[u8], from: usize, to: usize) -> u32 {
    bytes[from..to].iter().filter(|&&c| c == b'\n').count() as u32
}

/// 把 `bytes[from..to)` 原样追加到 `out`（按完整 UTF-8 字符），返回其中的换行符个数。
fn copy_text(bytes: &[u8], from: usize, to: usize, out: &mut String) -> u32 {
    let mut newlines = 0;
    let mut i = from;
    while i < to {
        let (ch, w) = decode_char(bytes, i);
        if ch == '\n' {
            newlines += 1;
        }
        out.push(ch);
        i += w;
    }
    newlines
}

// ===========================================================================
// 切分
// ===========================================================================

/// 剥离 SQL 开头的前导空白与注释（`--` / `#` 行注释、`/* */` 块注释），
/// 返回剩余部分的切片（零拷贝）。供"首关键字分类"场景使用（如
/// `is_query_stmt`）：带前导注释的 `-- 注释\nSELECT ...` 若不剥注释，
/// 首 token 是 `--`，会被当成非查询走 execute 路径、结果集被静默排空。
/// 无需处理字符串字面量——合法语句不会以引号开头。
pub fn strip_leading_comments(sql: &str) -> &str {
    // 注释按最宽松的规则识别（`--`、`#`、`/* */` 都算）：调用方不知道方言，
    // 而前导注释剥与不剥只影响识别首关键字的起点。
    let opts = ScanOpts {
        backslash_escape: true,
        hash_comment: true,
        dash_dash_needs_space: false,
        dollar_quote: false,
    };
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match next_span(bytes, i, opts) {
            Span::Code(_) if bytes[i].is_ascii_whitespace() => i += 1,
            Span::Comment { len, .. } => i += len,
            _ => break,
        }
    }
    &sql[i..]
}

/// 按引号与注释外的顶层 `;` 切分 SQL（方言感知，供只读校验等逐语句复核
/// 场景复用）：字符串字面量（单/双/反引号，双写转义）与注释内的分号
/// 不是语句边界——裸 `split(';')` 会把 `WHERE c = 'a;b'` 的残段 `b'` 或
/// 注释里的分号后文切出来，首关键字判定必失败，导致合法只读查询被误拒。
///
/// 注释整段跳过（含 MySQL 可执行注释）：每个片段原样返回，其中的可执行
/// 内容由 [`crate::ai::tools::is_readonly_sql`] 的结构归一检出。
pub fn top_level_fragments<'a>(sql: &'a str, kind: &str) -> Vec<&'a str> {
    let opts = SqlDialect::from_kind(kind).scan_opts();
    let bytes = sql.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match next_span(bytes, i, opts) {
            Span::Code(_) if bytes[i] == b';' => {
                out.push(&sql[start..i]);
                start = i + 1;
                i += 1;
            }
            span => i += span_len(span),
        }
    }
    out.push(&sql[start..]);
    out
}

fn split_inner(script: &str, dialect: SqlDialect) -> Vec<ScriptStatement> {
    let opts = dialect.scan_opts();
    let bytes = script.as_bytes();
    let mut out = Vec::new();
    // 当前语句缓冲与起始行。
    let mut cur = String::new();
    let mut cur_line: u32 = 0;
    let mut line: u32 = 1;
    // 行首（自上一换行后未消费任何非空白内容）——DELIMITER / GO 的识别条件。
    let mut at_line_start = true;
    let mut has_content = false; // 当前语句是否有非空白内容

    macro_rules! flush {
        () => {
            let sql = cur.trim().to_string();
            if !sql.is_empty() {
                out.push(ScriptStatement {
                    sql,
                    line: cur_line,
                });
            }
            cur.clear();
            has_content = false;
        };
    }

    let mut i = 0usize;
    while i < bytes.len() {
        // MySQL DELIMITER：行首且当前语句无内容时识别（引号 / 注释里不会轮到这里
        // 之外的位置——见下方按片段分派，这两处检查只在代码字符上命中）。
        if dialect == SqlDialect::MySql
            && at_line_start
            && !has_content
            && starts_with_ignore_case(&bytes[i..], b"delimiter")
        {
            // 取该行剩余部分为新分隔符。
            let line_rest_end = bytes[i..]
                .iter()
                .position(|&c| c == b'\n')
                .map(|p| i + p)
                .unwrap_or(bytes.len());
            let new_delim = String::from_utf8_lossy(&bytes[i + "delimiter".len()..line_rest_end])
                .trim()
                .to_string();
            // DELIMITER 行本身不作为语句输出。
            i = line_rest_end;
            // 后续分隔符切换：进入"自定义分隔符模式"。
            return split_with_delimiter(
                &bytes[i..],
                line,
                new_delim.as_bytes().to_vec(),
                out,
            );
        }

        // SQL Server GO：行首整词（前后为空白/行尾）。
        if dialect == SqlDialect::SqlServer
            && at_line_start
            && starts_with_ignore_case(&bytes[i..], b"go")
        {
            let after = i + 2;
            let next = bytes.get(after).copied();
            if matches!(next, None | Some(b'\n') | Some(b'\r') | Some(b' ') | Some(b'\t')) {
                // GO 行 = 语句边界：当前语句收尾（若非空）。
                flush!();
                at_line_start = true;
                i = after;
                continue;
            }
        }

        match next_span(bytes, i, opts) {
            // 引号串 / 美元引号串：原样并入当前语句。
            Span::Quoted(len) | Span::DollarQuoted { len, .. } => {
                if !has_content {
                    cur_line = line;
                    has_content = true;
                }
                line += copy_text(bytes, i, i + len, &mut cur);
                i += len;
                at_line_start = false;
            }
            Span::Comment {
                len,
                executable_opener,
            } => match executable_opener {
                // MySQL / MariaDB 可执行注释的内容会被服务端真实执行：保留开头
                // 标记，里面的内容当代码继续扫描。以前的切分器把它当普通注释丢掉，
                // `INSERT /*! IGNORE */ INTO …` 执行时就少了 IGNORE。
                Some(opener_len) => {
                    if !has_content {
                        cur_line = line;
                        has_content = true;
                    }
                    copy_text(bytes, i, i + opener_len, &mut cur);
                    i += opener_len;
                    at_line_start = false;
                }
                // 普通注释不进入语句文本（行号照计）。
                None => {
                    line += count_newlines(bytes, i, i + len);
                    i += len;
                }
            },
            Span::Code(w) => match bytes[i] {
                b'\n' => {
                    line += 1;
                    at_line_start = true;
                    cur.push('\n');
                    i += w;
                }
                b';' => {
                    // 语句边界。
                    flush!();
                    at_line_start = false;
                    i += w;
                }
                b if b.is_ascii_whitespace() => {
                    cur.push(b as char);
                    i += w;
                }
                _ => {
                    if !has_content {
                        cur_line = line;
                        has_content = true;
                    }
                    copy_text(bytes, i, i + w, &mut cur);
                    at_line_start = false;
                    i += w;
                }
            },
        }
    }
    flush!();
    out
}

/// 自定义分隔符模式（MySQL DELIMITER 之后）：分号不再切分，仅切新分隔符。
/// `out` 携带 DELIMITER 之前已切出的语句（通常为空）。
///
/// 与 [`split_inner`] 不同，这里引号串和注释**原样复制**进语句（存储过程体里的
/// 注释要保留），只有分隔符不落在它们里面。
fn split_with_delimiter(
    bytes: &[u8],
    mut line: u32,
    delimiter: Vec<u8>,
    mut out: Vec<ScriptStatement>,
) -> Vec<ScriptStatement> {
    if delimiter.is_empty() {
        // 空分隔符（非法输入）：退回分号模式继续。
        return split_inner(&String::from_utf8_lossy(bytes), SqlDialect::MySql);
    }
    // DELIMITER 模式仅 MySQL。
    let opts = SqlDialect::MySql.scan_opts();
    let mut cur = String::new();
    let mut cur_line = line;
    let mut has_content = false;
    let mut i = 0usize;
    while i < bytes.len() {
        // 分隔符前缀匹配即切分（语句文本中出现分隔符 = 边界，本就是其语义）。
        if bytes[i..].starts_with(&delimiter) {
            let sql = cur.trim().to_string();
            if !sql.is_empty() {
                out.push(ScriptStatement { sql, line: cur_line });
            }
            cur.clear();
            has_content = false;
            i += delimiter.len();
            // 跳过该行剩余空白/换行。
            while i < bytes.len() && (bytes[i] == b'\n' || bytes[i] == b'\r' || bytes[i] == b' ') {
                if bytes[i] == b'\n' {
                    line += 1;
                }
                i += 1;
            }
            continue;
        }
        // 恢复 `DELIMITER ;`：**仅当当前语句无内容**时识别（防止
        // `SELECT delimiter FROM t` 这类把列名当命令、语句被错误切分）。
        if (bytes[i] == b'D' || bytes[i] == b'd') && !has_content {
            if starts_with_ignore_case(&bytes[i..], b"delimiter") {
                let line_rest_end = bytes[i..]
                    .iter()
                    .position(|&c| c == b'\n')
                    .map(|p| i + p)
                    .unwrap_or(bytes.len());
                let next_delim =
                    String::from_utf8_lossy(&bytes[i + "delimiter".len()..line_rest_end])
                        .trim()
                        .to_string();
                i = line_rest_end;
                if next_delim == ";" {
                    // 退回普通模式处理剩余部分。
                    let rest = split_inner(&String::from_utf8_lossy(&bytes[i..]), SqlDialect::MySql);
                    out.extend(rest);
                    return out;
                }
                return split_with_delimiter(&bytes[i..], line, next_delim.into_bytes(), out);
            }
        }
        // 其余按词法片段整段复制：引号串、注释里的分隔符文本不是边界。
        let len = span_len(next_span(bytes, i, opts));
        if !has_content && !bytes[i..i + len].iter().all(|c| c.is_ascii_whitespace()) {
            cur_line = line;
            has_content = true;
        }
        line += copy_text(bytes, i, i + len, &mut cur);
        i += len;
    }
    let sql = cur.trim().to_string();
    if !sql.is_empty() {
        out.push(ScriptStatement { sql, line: cur_line });
    }
    out
}

/// 前缀匹配（大小写不敏感）。
fn starts_with_ignore_case(haystack: &[u8], prefix: &[u8]) -> bool {
    haystack.len() >= prefix.len()
        && haystack[..prefix.len()].eq_ignore_ascii_case(prefix)
}

// ===========================================================================
// 单元测试
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn sqls(script: &str, kind: &str) -> Vec<String> {
        split_sql_script(script, kind)
            .into_iter()
            .map(|s| s.sql)
            .collect()
    }

    /// 基本多语句切分 + 行号。
    #[test]
    fn basic_split() {
        let stmts = split_sql_script("SELECT 1;\nSELECT 2;", "mysql");
        assert_eq!(stmts.len(), 2);
        assert_eq!(stmts[0].sql, "SELECT 1");
        assert_eq!(stmts[0].line, 1);
        assert_eq!(stmts[1].sql, "SELECT 2");
        assert_eq!(stmts[1].line, 2);
    }

    /// 字符串内的分号不切分；注释内的分号也不切分。
    #[test]
    fn semicolons_in_strings_and_comments() {
        let out = sqls(
            "SELECT 'a;b' AS x; -- comment; here\nSELECT 2; /* block ; */ SELECT 3;",
            "mysql",
        );
        assert_eq!(out, vec!["SELECT 'a;b' AS x", "SELECT 2", "SELECT 3"]);
    }

    /// 双写引号转义 + 反斜杠转义。
    #[test]
    fn quote_escaping() {
        let out = sqls(r#"INSERT INTO t VALUES ('it''s; ok', "d;q"); SELECT 2;"#, "mysql");
        assert_eq!(out.len(), 2);
        assert!(out[0].contains("it''s; ok"));
        assert_eq!(out[1], "SELECT 2");
    }

    /// MySQL DELIMITER：存储过程体合并为一条。
    #[test]
    fn mysql_delimiter_procedure() {
        let script = "DROP PROCEDURE IF EXISTS p;\nDELIMITER $$\nCREATE PROCEDURE p()\nBEGIN\n  SELECT 1; SELECT 2;\nEND$$\nDELIMITER ;\nCALL p();";
        let out = sqls(script, "mysql");
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], "DROP PROCEDURE IF EXISTS p");
        assert!(out[1].starts_with("CREATE PROCEDURE"));
        assert!(out[1].contains("SELECT 1; SELECT 2;"));
        assert!(out[1].ends_with("END"));
        assert_eq!(out[2], "CALL p()");
    }

    /// PostgreSQL dollar-quoting：函数体内的分号不切分。
    #[test]
    fn postgres_dollar_quoting() {
        let script =
            "CREATE FUNCTION f() RETURNS int AS $$\nBEGIN\n  RETURN 1; -- inner;\nEND;\n$$ LANGUAGE plpgsql;\nSELECT f();";
        let out = sqls(script, "postgres");
        assert_eq!(out.len(), 2);
        assert!(out[0].contains("LANGUAGE plpgsql"));
        assert!(out[0].contains("RETURN 1; -- inner;"));
        assert_eq!(out[1], "SELECT f()");
    }

    /// SQL Server GO 批分隔符（行首整词、大小写不敏感）。
    #[test]
    fn sqlserver_go() {
        let script = "SELECT 1\ngo\nSELECT 'GOLDEN' AS g; -- go not at line start? \nSELECT 3\nGO\nSELECT 4";
        let out = sqls(script, "sqlserver");
        // SELECT 1 | SELECT 'GOLDEN'...; SELECT 3 | SELECT 4（GO 切批，; 仍切语句）
        assert_eq!(
            out,
            vec![
                "SELECT 1",
                "SELECT 'GOLDEN' AS g",
                "SELECT 3",
                "SELECT 4",
            ]
        );
    }

    /// 非 PG 方言不识别 dollar-quoting（$$ 内分号照切）。
    #[test]
    fn dollar_quote_only_for_pg() {
        let out = sqls("SELECT $$a;b$$", "mysql");
        // MySQL 视角：$$a 与 b$$ 被分号切开。
        assert_eq!(out, vec!["SELECT $$a", "b$$"]);
    }

    /// 行号跨注释/字符串推进。
    #[test]
    fn line_numbers_across_comments() {
        let stmts = split_sql_script("-- c1\n# c2\nSELECT\n1;\nSELECT 2;", "mysql");
        assert_eq!(stmts[0].line, 3);
        assert_eq!(stmts[1].line, 5);
    }

    /// 空脚本 / 纯注释。
    #[test]
    fn empty_and_comments_only() {
        assert!(split_sql_script("", "mysql").is_empty());
        assert!(split_sql_script("-- nothing\n/* here */", "mysql").is_empty());
    }

    /// 回归：多字节字符（中文）必须完整保留——旧实现按字节推进 + lossy
    /// 取首字符，中文字符串/列名会变成一串 U+FFFD 乱码。
    #[test]
    fn multibyte_characters_preserved() {
        let out = sqls("SELECT '中文数据' AS 备注; -- 中文注释\nSELECT 中文列 FROM 中文表;", "mysql");
        assert_eq!(out.len(), 2);
        assert!(out[0].contains("中文数据"), "字符串内中文被损坏: {:?}", out[0]);
        assert!(out[0].contains("备注"));
        assert!(out[1].contains("中文列"));
        assert!(out[1].contains("中文表"));
        // 无 U+FFFD。
        assert!(!out.iter().any(|s| s.contains('\u{FFFD}')));
    }

    /// 回归：PG dollar-quoting 函数体内的中文同样完整保留。
    #[test]
    fn multibyte_in_dollar_quote() {
        let script = "CREATE FUNCTION f() RETURNS text AS $$\nBEGIN\n  RETURN '中文';\nEND;\n$$ LANGUAGE plpgsql;\nSELECT 2;";
        let out = sqls(script, "postgres");
        assert_eq!(out.len(), 2);
        assert!(out[0].contains("中文"));
        assert!(!out[0].contains('\u{FFFD}'));
    }

    /// 回归：DELIMITER 模式下语句中的 delimiter **列名**不得触发分隔符切换
    /// （旧实现无"语句为空"守卫，`SELECT delimiter FROM t` 被错误切分）。
    #[test]
    fn delimiter_as_column_name_not_confused() {
        let script = "DELIMITER $$\nCREATE TRIGGER trg BEFORE INSERT ON logs FOR EACH ROW\nBEGIN\n  SET NEW.delimiter = ',';\nEND$$\nDELIMITER ;\nSELECT delimiter FROM t;";
        let out = sqls(script, "mysql");
        // 触发器体一条 + SELECT 一条；触发器体内的 delimiter 列名不切分。
        assert_eq!(out.len(), 2);
        assert!(out[0].contains("SET NEW.delimiter = ',';"));
        assert_eq!(out[1], "SELECT delimiter FROM t");
    }

    /// 回归：DELIMITER 模式下字符串/注释内的分隔符文本不是语句边界
    /// （旧实现裸字节前缀匹配，`SET msg = 'Total: $$'` 被从字符串中间截断）。
    #[test]
    fn delimiter_inside_string_and_comment_not_split() {
        let script = "DELIMITER $$\nCREATE PROCEDURE p()\nBEGIN\n  SET msg = 'Total: $$';\n  SELECT 1; -- $$ here\nEND$$\nDELIMITER ;\nSELECT 2;";
        let out = sqls(script, "mysql");
        assert_eq!(out.len(), 2, "字符串/注释内的 $$ 不应切分: {out:?}");
        assert!(out[0].contains("'Total: $$'"));
        assert!(out[0].ends_with("END"));
        assert_eq!(out[1], "SELECT 2");
    }

    /// 回归：MySQL 方言 `--` 后无空白是减法而非注释（PG/SQLite 恒为注释）。
    #[test]
    fn mysql_dash_dash_without_whitespace_is_minus() {
        assert_eq!(sqls("SELECT 3--1;", "mysql"), vec!["SELECT 3--1"]);
        assert_eq!(sqls("SELECT 3--1;", "postgres"), vec!["SELECT 3"]);
        // 行尾（输入结束）的 -- 仍是注释。
        assert_eq!(sqls("SELECT 3--", "mysql"), vec!["SELECT 3"]);
    }

    /// 回归：反斜杠转义仅 MySQL 方言——PG/SQLite 标准模式下 `\'` 就是闭引号。
    #[test]
    fn backslash_escape_is_mysql_only() {
        // PG：'C:\temp\' 是完整字符串，分号正常切分。
        let out = sqls("SELECT 'C:\\temp\\'; SELECT 2;", "postgres");
        assert_eq!(out, vec!["SELECT 'C:\\temp\\'", "SELECT 2"]);
        // MySQL：\' 被视为转义，字符串吞掉后面的分号（与 mysql 客户端一致）。
        let out = sqls("SELECT 'a\\'; SELECT 2;", "mysql");
        assert_eq!(out.len(), 1);
    }

    /// top_level_fragments：字符串内的分号不切分（供只读校验复用）。
    #[test]
    fn top_level_fragments_skip_quoted_semicolons() {
        let frags = top_level_fragments("SELECT * FROM t WHERE c = 'a;b'; SELECT 2", "mysql");
        assert_eq!(frags, vec!["SELECT * FROM t WHERE c = 'a;b'", " SELECT 2"]);
        // 双写引号转义。
        let frags = top_level_fragments("SELECT 'it''s;ok'; SELECT 2", "mysql");
        assert_eq!(frags.len(), 2);
    }

    /// 回归（只读误拒）：注释里的分号不是语句边界——`-- note; later` 若被
    /// 切开，残段 `later` 的首关键字判定必失败，合法只读查询被整条拒绝。
    #[test]
    fn top_level_fragments_skip_comment_semicolons() {
        let frags = top_level_fragments("SELECT 1 -- note; later\n", "mysql");
        assert_eq!(frags, vec!["SELECT 1 -- note; later\n"]);
        let frags = top_level_fragments("/* a; b */ SELECT 1; SELECT 2", "postgres");
        assert_eq!(frags.len(), 2);
        // MySQL `#` 行注释内的分号同样不切分。
        let frags = top_level_fragments("SELECT 1 # note; later\n; SELECT 2", "mysql");
        assert_eq!(frags.len(), 2);
        assert!(frags[0].contains("# note; later"));
    }

    /// 回归（只读绕过防护）：PG 的 `#` 是 XOR 运算符而非注释——若按注释吞到
    /// 行尾，`SELECT a # b; DROP ...` 的 DROP 会被藏进注释、只读校验被绕过。
    #[test]
    fn top_level_fragments_hash_is_not_comment_outside_mysql() {
        let frags = top_level_fragments("SELECT 1 # 2; DROP TABLE t", "postgres");
        assert_eq!(frags.len(), 2);
        assert_eq!(frags[1].trim(), "DROP TABLE t");
    }

    /// strip_leading_comments：前导空白/行注释/块注释逐层剥离，取首个有效
    /// 关键字场景（is_query_stmt 分类用）。
    #[test]
    fn strip_leading_comments_variants() {
        assert_eq!(strip_leading_comments("  \n SELECT 1"), "SELECT 1");
        assert_eq!(strip_leading_comments("-- note\nSELECT 1"), "SELECT 1");
        assert_eq!(strip_leading_comments("# note\nSELECT 1"), "SELECT 1");
        assert_eq!(strip_leading_comments("/* a */ /* b */ SELECT 1"), "SELECT 1");
        // 非前导注释不剥离。
        assert_eq!(strip_leading_comments("SELECT 1 -- tail"), "SELECT 1 -- tail");
        // 全注释 → 空串。
        assert_eq!(strip_leading_comments("-- only comment\n"), "");
    }

    /// #36：MySQL 可执行注释的内容会被服务端真实执行，切分时必须保留——以前的
    /// 切分器把它当普通注释丢掉，`INSERT /*! IGNORE */ INTO …` 执行时就少了 IGNORE。
    #[test]
    fn executable_comments_are_kept() {
        let stmts = split_sql_script("INSERT /*! IGNORE */ INTO t VALUES (1);", "mysql");
        assert_eq!(stmts.len(), 1);
        assert_eq!(stmts[0].sql, "INSERT /*! IGNORE */ INTO t VALUES (1)");
        // MariaDB 写法 `/*M!` 同样保留。
        let stmts = split_sql_script("SELECT /*M!100100 1 + 1 */ AS x;", "mysql");
        assert_eq!(stmts[0].sql, "SELECT /*M!100100 1 + 1 */ AS x");
    }

    /// 可执行注释里的内容是代码，其中的分号是语句边界；普通注释里的不是。
    #[test]
    fn semicolon_inside_executable_comment_splits() {
        assert_eq!(
            sqls("SELECT 1 /*! ; */ SELECT 2;", "mysql"),
            ["SELECT 1 /*!", "*/ SELECT 2"]
        );
        // 普通注释不进入语句文本，两侧的空白各留一个。
        assert_eq!(
            sqls("SELECT 1 /* ; */ SELECT 2;", "mysql"),
            ["SELECT 1  SELECT 2"]
        );
    }

    /// #36：全项目唯一的 SQL 词法器。各片段的类型与长度。
    #[test]
    fn next_span_classifies_fragments() {
        const MYSQL: ScanOpts = ScanOpts {
            backslash_escape: true,
            hash_comment: true,
            dash_dash_needs_space: true,
            dollar_quote: false,
        };
        const PG: ScanOpts = ScanOpts {
            backslash_escape: false,
            hash_comment: false,
            dash_dash_needs_space: true,
            dollar_quote: true,
        };

        // 引号串：反斜杠转义随方言。
        assert_eq!(next_span(b"'a\\'b' x", 0, MYSQL), Span::Quoted(6));
        assert_eq!(next_span(b"'a\\'b' x", 0, PG), Span::Quoted(4));
        // 未闭合的引号一直到结尾；双写引号是转义。
        assert_eq!(next_span(b"'it''s", 0, PG), Span::Quoted(6));
        assert_eq!(next_span(b"'abc", 0, PG), Span::Quoted(4));

        // 行注释。
        assert_eq!(
            next_span(b"# c\nx", 0, MYSQL),
            Span::Comment { len: 3, executable_opener: None }
        );
        assert_eq!(next_span(b"# c", 0, PG), Span::Code(1));
        assert_eq!(
            next_span(b"-- c\nx", 0, PG),
            Span::Comment { len: 4, executable_opener: None }
        );
        // `--` 后不是空白：MySQL / PG 解释下都是减法。
        assert_eq!(next_span(b"--1", 0, MYSQL), Span::Code(1));

        // 块注释：普通 / MySQL 可执行 / MariaDB 可执行。
        assert_eq!(
            next_span(b"/* e */x", 0, PG),
            Span::Comment { len: 7, executable_opener: None }
        );
        assert_eq!(
            next_span(b"/*! x */", 0, MYSQL),
            Span::Comment { len: 8, executable_opener: Some(3) }
        );
        assert_eq!(
            next_span(b"/*M! x */", 0, MYSQL),
            Span::Comment { len: 9, executable_opener: Some(4) }
        );

        // 美元引号：闭合 / 未闭合 / `$1$` 不是美元引号。
        assert_eq!(
            next_span(b"$$a;b$$ x", 0, PG),
            Span::DollarQuoted { len: 7, closed: true }
        );
        assert_eq!(
            next_span(b"$$abc", 0, PG),
            Span::DollarQuoted { len: 5, closed: false }
        );
        assert_eq!(next_span(b"$1$x", 0, PG), Span::Code(1));
        assert_eq!(next_span(b"$$a$$", 0, MYSQL), Span::Code(1));

        // 普通代码：按完整 UTF-8 字符推进。
        assert_eq!(next_span("中".as_bytes(), 0, PG), Span::Code(3));
        assert_eq!(next_span(b";", 0, PG), Span::Code(1));
    }
}
