//! 本地技能目录：加载 Agent Skills 格式的本地技能库。
//!
//! # 目录约定
//!
//! 与 Claude Code / Agent Skills 规范一致：每个技能是一个含 `SKILL.md` 的目录。
//! `SKILL.md` 开头是 YAML frontmatter（`name` / `description`），其后是给模型看的
//! 正文；技能可自带附带文件（`RED_TEAM.md`、`references/*.md`、`scripts/*` 等），
//! 正文里用相对路径引用——`./X.md` 是技能目录内的文件，`../shared/X.md`、
//! `../别的技能/SKILL.md` 指向同级的其它目录。
//!
//! [`scan_root`] 从根目录向下找 `SKILL.md`（深度 ≤ [`MAX_DEPTH`]），三种常见布局
//! 都能识别：
//! - 单技能仓库：根目录本身含 `SKILL.md`；
//! - `~/.claude/skills`：根目录的每个子目录是一个技能；
//! - 技能集合仓库（如 sec-audit-skills）：`<仓库>/skills/<技能>/SKILL.md`。
//!
//! # 安全
//!
//! 模型只能按「技能名 + 相对路径」取文件（[`load`]）：路径先按分量做词法归并
//! （`..` 最多退到技能根目录），再对解析链接后的真实路径做包含性校验，因此读不到
//! 技能根目录以外的文件。

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 扫描的最大目录深度（根目录为 0）。`<集合仓库>/skills/<技能>` 深度为 2，
/// 再留两级余量（如 `<插件仓库>/plugins/<插件>/skills/<技能>`）。
const MAX_DEPTH: usize = 4;
/// 单次扫描最多访问的目录数：误指到很大的目录（盘符根、用户主目录）时不至于
/// 遍历过久，达到上限即停止并在 [`ScanReport::warnings`] 里提示。
const MAX_DIRS: usize = 20_000;
/// 单个技能库最多收录的技能数。
const MAX_SKILLS: usize = 500;
/// 读取 `SKILL.md` 头部（frontmatter）的字节数；frontmatter 超出即视为没有。
const FRONTMATTER_MAX_BYTES: usize = 16 * 1024;
/// 单个技能文件回填给模型的内容上限（64 KiB）。超出只保留开头并注明。
pub const MAX_FILE_BYTES: usize = 64 * 1024;
/// 加载技能主文件时列出的附带文件数上限。
const MAX_LISTED_FILES: usize = 100;
/// frontmatter 字段保留的字符数上限（Agent Skills 规范对 description 的上限）。
const MAX_FIELD_CHARS: usize = 1024;

/// 扫描到的一个本地技能（技能目录 + `SKILL.md` frontmatter 里的元数据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSkill {
    /// 技能名：frontmatter 的 `name`，缺失时为目录名。`load_skill` 按它定位技能。
    pub name: String,
    /// frontmatter 的 `description`（折成单行）。
    pub description: String,
    /// 技能目录相对技能根目录的路径（`/` 分隔，如 `skills/hack`；根目录本身是
    /// 技能时为空）。
    pub rel_dir: String,
    /// 主文件名（通常 `SKILL.md`，保留磁盘上的实际大小写）。
    pub entry: String,
}

/// 一次扫描的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanReport {
    /// 技能清单，按名称排序。
    pub skills: Vec<LocalSkill>,
    /// 不影响使用的异常（frontmatter 缺字段、技能重名、扫描提前停止等），供设置页展示。
    pub warnings: Vec<String>,
}

/// 加载出的一个技能文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillContent {
    /// 文件正文（`SKILL.md` 已去掉 frontmatter）。
    pub content: String,
    /// 文件超过 [`MAX_FILE_BYTES`]，正文只保留了开头部分。
    pub truncated: bool,
    /// 实际加载的文件，相对技能目录（主文件即 `SKILL.md`）。
    pub path: String,
    /// 技能目录内的附带文件（相对技能目录、`/` 分隔）；仅加载主文件时列出。
    pub files: Vec<String>,
}

// ===========================================================================
// 扫描
// ===========================================================================

/// 展开 `~`（后跟分隔符或到结尾）为用户主目录，其余原样返回。
fn expand_user_dir(raw: &str) -> PathBuf {
    let mut components = Path::new(raw).components();
    if let Some(Component::Normal(first)) = components.next() {
        if first == "~" {
            if let Some(home) = dirs::home_dir() {
                return components.fold(home, |path, c| path.join(c.as_os_str()));
            }
        }
    }
    Path::new(raw).to_path_buf()
}

fn validate_root(root: &Path) -> Result<(), String> {
    if !root.is_absolute() {
        return Err(format!("技能目录必须是绝对路径：{}", root.display()));
    }
    match fs::metadata(root) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(format!("技能目录不是一个目录：{}", root.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Err(format!("技能目录不存在：{}", root.display()))
        }
        Err(e) => Err(format!("技能目录不可访问：{}（{e}）", root.display())),
    }
}

fn is_skill_entry(name: &OsStr) -> bool {
    name.to_string_lossy().eq_ignore_ascii_case("SKILL.md")
}

/// 目录下的 `SKILL.md` 条目名（磁盘上的实际大小写）；没有返回 None。
fn skill_entry_in(dir: &Path) -> Option<String> {
    let entries = fs::read_dir(dir).ok()?;
    entries
        .filter_map(Result::ok)
        .find(|e| is_skill_entry(&e.file_name()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
}

/// 读目录并按名称排序（`read_dir` 的返回顺序取决于文件系统，排序后扫描结果稳定）。
fn read_sorted(dir: &Path) -> Option<Vec<fs::DirEntry>> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir).ok()?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name().to_string_lossy().to_lowercase());
    Some(entries)
}

/// 目录扫描器：`walk` 期间累计技能与提示。
struct Scanner {
    dirs_left: usize,
    skills: Vec<LocalSkill>,
    names: HashSet<String>,
    warnings: Vec<String>,
    /// 因超出 [`MAX_DIRS`] / [`MAX_SKILLS`] 提前停止。
    stopped: bool,
}

impl Scanner {
    /// 扫描 `dir`（相对技能根目录的路径为 `rel`，根为空串）。
    fn walk(&mut self, dir: &Path, rel: &str, depth: usize) {
        if self.dirs_left == 0 {
            self.stopped = true;
            return;
        }
        self.dirs_left -= 1;
        // 读不了的目录（无权限等）跳过，不影响其余技能。
        let Some(entries) = read_sorted(dir) else {
            return;
        };
        // 技能目录：不再向下找（技能里内嵌的 SKILL.md 不单独算技能）。
        if let Some(entry) = entries.iter().find(|e| is_skill_entry(&e.file_name())) {
            self.add_skill(dir, rel, &entry.file_name().to_string_lossy());
            return;
        }
        if depth >= MAX_DEPTH {
            return;
        }
        for entry in entries {
            if self.dirs_left == 0 {
                self.stopped = true;
                return;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            // 隐藏目录（.git / .obsidian 等）与 node_modules 里不会有技能。
            if name.starts_with('.') || name == "node_modules" {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if file_type.is_symlink() {
                // 链接进来的目录（install.sh 把技能逐个软链进 ~/.claude/skills）：
                // 只认它直接含 SKILL.md 的情况，不向下遍历——防成环，也防顺着
                // 链接扫到技能目录之外。
                let is_dir = fs::metadata(entry.path()).is_ok_and(|m| m.is_dir());
                if is_dir {
                    if let Some(entry_name) = skill_entry_in(&entry.path()) {
                        self.add_skill(&entry.path(), &child_rel, &entry_name);
                    }
                }
                continue;
            }
            if file_type.is_dir() {
                self.walk(&entry.path(), &child_rel, depth + 1);
            }
        }
    }

    /// 收录一个技能目录：读 `SKILL.md` 头部解析 name / description。
    fn add_skill(&mut self, dir: &Path, rel: &str, entry: &str) {
        let dir_name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let text = read_prefix(&dir.join(entry), FRONTMATTER_MAX_BYTES)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        let fm = parse_frontmatter(&text);
        let has_name = fm.name.is_some();
        let name = fm.name.clone().unwrap_or_else(|| dir_name.clone());
        let label = if rel.is_empty() {
            entry.to_string()
        } else {
            format!("{rel}/{entry}")
        };
        if self.skills.len() >= MAX_SKILLS {
            self.stopped = true;
            return;
        }
        if !self.names.insert(name.clone()) {
            let kept = self
                .skills
                .iter()
                .find(|s| s.name == name)
                .map(|s| s.rel_dir.as_str())
                .unwrap_or_default();
            let kept = if kept.is_empty() { "根目录" } else { kept };
            self.warnings.push(format!(
                "技能「{name}」重复出现（{label}），已保留先找到的 {kept}"
            ));
            return;
        }
        if !has_name {
            self.warnings.push(format!(
                "{label} 的 frontmatter 缺少 name，已按目录名「{dir_name}」加载"
            ));
        }
        self.skills.push(LocalSkill {
            name,
            description: fm.description.unwrap_or_default(),
            rel_dir: rel.to_string(),
            entry: entry.to_string(),
        });
    }
}

/// 扫描技能根目录，返回技能清单（名称 + 描述）。
///
/// `root` 为空、不是绝对路径或不可访问时报错（文案直接给设置页展示）。
pub fn scan_root(root: &str) -> Result<ScanReport, String> {
    let root_dir = expand_user_dir(root.trim());
    validate_root(&root_dir)?;
    let mut scanner = Scanner {
        dirs_left: MAX_DIRS,
        skills: Vec::new(),
        names: HashSet::new(),
        warnings: Vec::new(),
        stopped: false,
    };
    scanner.walk(&root_dir, "", 0);
    let Scanner {
        mut skills,
        mut warnings,
        stopped,
        ..
    } = scanner;
    skills.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    if stopped {
        warnings.push(format!(
            "技能目录过大：扫描在 {} 个目录 / {} 个技能处提前停止，请把目录指向更具体的位置",
            MAX_DIRS, MAX_SKILLS
        ));
    }
    warnings.sort_unstable();
    warnings.dedup();
    Ok(ScanReport { skills, warnings })
}

// ===========================================================================
// frontmatter
// ===========================================================================

/// `SKILL.md` 头部 frontmatter 的解析结果。
#[derive(Debug, Default, PartialEq, Eq)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    /// 正文起始的字节偏移（相对传入的全文）；没有 frontmatter 时为 0。
    body_start: usize,
}

/// 解析 `SKILL.md` 开头的 YAML frontmatter（`---` 包裹的键值区）。
///
/// 容错：UTF-8 BOM、CRLF 行尾、分隔符前后的空行。没有 frontmatter（首个非空行不是
/// `---`，或有始无终）时三个字段都是默认值，正文从 0 开始。
fn parse_frontmatter(text: &str) -> Frontmatter {
    let bom = if text.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    };
    let mut offset = 0;
    let mut opened = false;
    let mut body: Vec<&str> = Vec::new();
    for line in text[bom..].split_inclusive('\n') {
        let len = line.len();
        let line = line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim();
        if !opened {
            if trimmed.is_empty() {
                offset += len;
                continue;
            }
            if trimmed != "---" {
                return Frontmatter::default();
            }
            opened = true;
        } else if trimmed == "---" || trimmed == "..." {
            let (name, description) = parse_mapping(&body);
            return Frontmatter {
                name,
                description,
                body_start: bom + offset + len,
            };
        } else {
            body.push(line);
        }
        offset += len;
    }
    // 有始无终：当作没有 frontmatter。
    Frontmatter::default()
}

/// 解析 frontmatter 的顶层键值，只取 `name` / `description`，其余键跳过。
///
/// 是 YAML 的一个够用子集，不引第三方库：普通标量（含续行）、单/双引号标量、
/// 块标量（`|` 字面 / `>` 折叠）；嵌套的映射 / 序列整体跳过。两个取用字段都
/// 归一成单行，所以折叠 / 换行 / chomping 的差别不需要算准。
fn parse_mapping(lines: &[&str]) -> (Option<String>, Option<String>) {
    let mut name = None;
    let mut description = None;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let trimmed = line.trim();
        // 顶层键不缩进；缩进行属于上一个键的块，已在下面一并消费。
        if line.starts_with([' ', '\t']) || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = split_key(line) else {
            continue;
        };
        // 随后的缩进行（及其间的空行）属于这个键。
        let mut block: Vec<&str> = Vec::new();
        while i < lines.len() && (lines[i].starts_with([' ', '\t']) || lines[i].trim().is_empty()) {
            block.push(lines[i]);
            i += 1;
        }
        let inline = value.trim();
        let resolved = match inline.as_bytes().first() {
            // 块标量：`|` 字面 / `>` 折叠，可带 chomping / 缩进指示符（>-、|+ …）。
            Some(b'|') | Some(b'>') => Some(fold_lines(&block)),
            // 冒号后就有值：行内标量 + 续行（续行里出现 key: 说明是嵌套结构，丢弃）。
            Some(_) => {
                let mut value = unquote_scalar(inline);
                let continuations: Vec<&str> = block
                    .iter()
                    .copied()
                    .filter(|l| !l.trim().is_empty())
                    .collect();
                if continuations.iter().any(|l| is_nested_entry(l)) {
                    None
                } else {
                    for l in continuations {
                        value.push(' ');
                        value.push_str(l.trim());
                    }
                    Some(value)
                }
            }
            // 冒号后为空：随后的缩进块要么是多行普通标量，要么是嵌套结构（跳过）。
            None if !block.is_empty() => {
                if block.iter().any(|l| is_nested_entry(l)) {
                    None
                } else {
                    Some(fold_lines(&block))
                }
            }
            None => None,
        };
        // 空值不覆盖：`description:` 后面是嵌套结构时保持 None。
        let resolved = resolved.filter(|v| !v.trim().is_empty());
        match key.trim() {
            "name" if name.is_none() => name = resolved,
            "description" if description.is_none() => description = resolved,
            _ => {}
        }
    }
    // 两个字段的最终形态：归一成单行（折叠 / 换行的差别到此抹平），描述另限长。
    (
        name.map(|v| single_line(&v)),
        description.map(|v| single_line(&v).chars().take(MAX_FIELD_CHARS).collect()),
    )
}

/// 把 `key: value` 行拆成键与冒号后的原文（保留前导空格，便于区分「冒号后为空」）。
/// 冒号必须紧跟键且其后是空白或行尾（`url: http://x` 是键 url，不是 `url: http`）。
fn split_key(line: &str) -> Option<(&str, &str)> {
    let (key, rest) = line.split_once(':')?;
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some((key, rest))
}

/// 缩进行是不是嵌套结构的条目（`key: value` 或 `- item`）。
fn is_nested_entry(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.starts_with("- ") || trimmed == "-" {
        return true;
    }
    match trimmed.split_once(':') {
        Some((key, rest)) => {
            !key.is_empty()
                && !key.contains(char::is_whitespace)
                && (rest.is_empty() || rest.starts_with([' ', '\t']))
        }
        None => false,
    }
}

/// 把多行标量的各行 trim 后以空格拼接（非空行参与）。
fn fold_lines(lines: &[&str]) -> String {
    lines
        .iter()
        .filter_map(|l| {
            let t = l.trim();
            (!t.is_empty()).then_some(t)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 行内标量：去引号 / 转义、去行尾注释。
fn unquote_scalar(raw: &str) -> String {
    if let Some(inner) = raw.strip_prefix('\'') {
        let end = quoted_end(inner, '\'');
        return inner[..end].replace("''", "'");
    }
    if let Some(inner) = raw.strip_prefix('"') {
        let end = quoted_end(inner, '"');
        return unescape_double(&inner[..end]);
    }
    // 注释以「空白 + #」开始。
    raw.split_once(" #")
        .map(|(value, _)| value)
        .unwrap_or(raw)
        .trim_end()
        .to_string()
}

/// 引号标量的结束引号位置（`inner` 不含起始引号）。双引号里 `\"` 是转义；
/// 两种引号里连续两个引号表示一个字面引号。找不到结束引号则取到行尾。
fn quoted_end(inner: &str, quote: char) -> usize {
    let mut chars = inner.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\' && quote == '"' {
            chars.next();
            continue;
        }
        if ch == quote {
            if chars.peek().is_some_and(|(_, next)| *next == quote) {
                chars.next();
                continue;
            }
            return idx;
        }
    }
    inner.len()
}

/// 双引号标量的转义：只还原会改变字面内容的 `\"` 与 `\\`（`\n`、`\t` 等在后续
/// 归一单行时本来就是空白）。
fn unescape_double(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// 归一成单行：所有空白（换行、不间断空格、全角空格等）压成一个半角空格。
fn single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ===========================================================================
// 加载
// ===========================================================================

/// 以 `root` 为基准拼上 `/` 分隔的相对路径。
fn join_rel(root: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .filter(|part| !part.is_empty())
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

/// 解析要加载的文件，返回（真实路径，相对技能目录的展示路径）。
///
/// `file` 为空取技能主文件。否则按**技能目录**解析：逐分量词法归并，`..` 退到
/// 技能根目录为止（`../shared/X.md` 这类同级引用可用，再往上就拒绝）；随后对
/// 解析链接后的真实路径做包含性校验——必须落在技能根目录内，或落在**本技能**
/// 目录内（技能目录本身可能是链接进来的，见 [`Scanner::walk`]）。
fn resolve_file(
    root: &Path,
    skill_dir: &Path,
    skill: &LocalSkill,
    file: Option<&str>,
) -> Result<(PathBuf, String), String> {
    let rel = match file {
        None => return Ok((skill_dir.join(&skill.entry), skill.entry.clone())),
        Some(rel) => rel,
    };
    // parts 是目标相对技能根目录的路径：从技能目录出发，`..` 退到根目录为止。
    let mut parts: Vec<String> = skill
        .rel_dir
        .split('/')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    for component in Path::new(rel).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => parts.push(name.to_string_lossy().into_owned()),
            Component::ParentDir => {
                if parts.is_empty() {
                    return Err(format!("路径「{rel}」超出技能目录范围，已拒绝"));
                }
                parts.pop();
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(format!(
                    "路径「{rel}」必须是相对技能目录的路径，不接受绝对路径"
                ));
            }
        }
    }
    let display = rel.replace('\\', "/");
    let lexical = join_rel(root, &parts.join("/"));
    let real = lexical
        .canonicalize()
        .map_err(|_| format!("文件不存在或不可访问：{display}"))?;
    let real_root = root
        .canonicalize()
        .map_err(|e| format!("技能目录不可访问：{e}"))?;
    if !real.starts_with(&real_root) {
        let real_skill_dir = skill_dir
            .canonicalize()
            .unwrap_or_else(|_| skill_dir.to_path_buf());
        if !real.starts_with(&real_skill_dir) {
            return Err(format!("路径「{display}」超出技能目录范围，已拒绝"));
        }
    }
    if !real.is_file() {
        return Err(format!("「{display}」不是文件"));
    }
    Ok((real, display))
}

/// 列出技能目录内的附带文件（递归，不跟随链接），路径相对技能目录、`/` 分隔。
/// 隐藏条目与主文件本身不在列表里。
fn list_skill_files(skill_dir: &Path, entry: &str) -> Vec<String> {
    fn collect(dir: &Path, rel: &str, depth: usize, entry: &str, out: &mut Vec<String>) {
        if out.len() >= MAX_LISTED_FILES || depth > 3 {
            return;
        }
        for item in read_sorted(dir).into_iter().flatten() {
            if out.len() >= MAX_LISTED_FILES {
                return;
            }
            let name = item.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(file_type) = item.file_type() else {
                continue;
            };
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if file_type.is_dir() {
                collect(&item.path(), &child_rel, depth + 1, entry, out);
            } else if file_type.is_file() && !(depth == 0 && name.eq_ignore_ascii_case(entry)) {
                out.push(child_rel);
            }
        }
    }
    let mut out = Vec::new();
    collect(skill_dir, "", 0, entry, &mut out);
    out
}

/// 读取文件开头最多 `max` 字节（frontmatter 只在文件头部；也避免整读超大文件）。
fn read_prefix(path: &Path, max: usize) -> io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let mut buf = Vec::new();
    file.take(max as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// 字节解码为文本：二进制（含 NUL）/ 非 UTF-8 拒绝。`truncated` 时截断处可能切在
/// 多字节字符中间，按有损解码后去掉结尾的不完整字符。
fn decode_text(data: &[u8], truncated: bool) -> Result<String, String> {
    if data.contains(&0) {
        return Err("不是文本文件（二进制内容）".into());
    }
    if truncated {
        let mut text = String::from_utf8_lossy(data).into_owned();
        if text.ends_with('\u{FFFD}') {
            text.pop();
        }
        return Ok(text);
    }
    String::from_utf8(data.to_vec()).map_err(|_| "不是 UTF-8 编码的文本文件".to_string())
}

/// 按技能名加载一个技能文件。
///
/// `file` 为空：取技能主文件（`SKILL.md`），去掉 frontmatter，并列出技能目录内的
/// 附带文件。`file` 非空：取该附带文件，路径相对**技能目录**（`RED_TEAM.md`、
/// `references/x.md`），技能间的相对引用按正文原样传入即可
/// （`../shared/X.md`、`../别的技能/SKILL.md`，同样是 `SKILL.md` 时也去掉 frontmatter）。
///
/// 每次都重新扫描：技能文件的增删改不用重启就能生效。
pub fn load(
    root: &str,
    name: &str,
    file: Option<&str>,
) -> Result<(LocalSkill, SkillContent), String> {
    let file = file.map(str::trim).filter(|f| !f.is_empty());
    let report = scan_root(root)?;
    let index = report
        .skills
        .iter()
        .position(|s| s.name == name)
        .or_else(|| {
            report
                .skills
                .iter()
                .position(|s| s.name.eq_ignore_ascii_case(name))
        })
        .ok_or_else(|| format!("技能目录里没有名为「{name}」的技能"))?;
    let skill = report.skills[index].clone();
    let root_dir = expand_user_dir(root.trim());
    let skill_dir = join_rel(&root_dir, &skill.rel_dir);
    let (path, display) = resolve_file(&root_dir, &skill_dir, &skill, file)?;

    let truncated = fs::metadata(&path)
        .map(|m| m.len() > MAX_FILE_BYTES as u64)
        .unwrap_or(false);
    let data = read_prefix(&path, MAX_FILE_BYTES).map_err(|e| format!("读取失败：{e}"))?;
    let text = decode_text(&data, truncated)?;
    // 主文件，以及引用到的别的技能的 SKILL.md：去掉 frontmatter（name / description
    // 已在技能目录里给过模型）。
    let is_skill_md = Path::new(&display).file_name().is_some_and(is_skill_entry);
    let body_start = if is_skill_md {
        parse_frontmatter(&text).body_start
    } else {
        0
    };
    let files = if file.is_none() {
        list_skill_files(&skill_dir, &skill.entry)
    } else {
        Vec::new()
    };
    Ok((
        skill,
        SkillContent {
            content: text[body_start..].trim().to_string(),
            truncated,
            path: display,
            files,
        },
    ))
}

/// 把一次加载的结果拼成回填给模型的文本（AI 助手的 `load_skill` 工具与 MCP 的
/// `load_skill` 工具共用同一格式）。`is_main` 为真表示加载的是技能主文件
/// （`SKILL.md`），否则是某个附带文件。
pub fn format_loaded(skill: &LocalSkill, content: &SkillContent, is_main: bool) -> String {
    let location = if skill.rel_dir.is_empty() {
        skill.entry.clone()
    } else {
        format!("{}/{}", skill.rel_dir, skill.entry)
    };
    let mut out = if is_main {
        format!(
            "技能「{}」完整内容如下（本地技能 {}）：\n{}",
            skill.name, location, content.content
        )
    } else {
        format!(
            "本地技能「{}」的附带文件 {} 内容如下：\n{}",
            skill.name, content.path, content.content
        )
    };
    if content.truncated {
        out.push_str("\n\n[文件过长，只加载了开头部分]");
    }
    if !content.files.is_empty() {
        out.push_str(&format!(
            "\n\n---\n该技能目录内还有以下文件，需要时继续调用 load_skill（name 仍传「{}」，\
file 传相对路径）：\n",
            skill.name
        ));
        let lines: Vec<String> = content.files.iter().map(|f| format!("- {f}")).collect();
        out.push_str(&lines.join("\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用临时目录：唯一路径，Drop 时整棵删除。
    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("xterm-skills-test-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        /// 临时目录下的子目录路径；`create` 为真时建出来。
        fn dir(&self, rel: &str) -> PathBuf {
            let path = self.0.join(rel);
            fs::create_dir_all(&path).unwrap();
            path
        }

        fn write(&self, rel: &str, content: &str) {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, content).unwrap();
        }

        /// 作为技能根目录传给 scan_root / load 的路径串。
        fn root(&self) -> String {
            self.0.to_string_lossy().into_owned()
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn names(report: &ScanReport) -> Vec<&str> {
        report.skills.iter().map(|s| s.name.as_str()).collect()
    }

    /// sec-audit-skills 那种集合仓库的最小样本：两个技能 + 同级共享资料。
    fn bundle() -> TempRoot {
        let tmp = TempRoot::new();
        tmp.write(
            "skills/alpha/SKILL.md",
            "---\nname: alpha\ndescription: >-\n  router skill\n---\n# Alpha\n\nSee [extra](./extra.md)\nand `../shared/RATING.md`, `../beta/SKILL.md`",
        );
        tmp.write("skills/alpha/extra.md", "extra body");
        tmp.write("skills/alpha/refs/deep.md", "deep body");
        tmp.write("skills/alpha/scripts/run.sh", "echo hi");
        tmp.write("skills/alpha/.hidden.md", "hidden");
        tmp.write(
            "skills/beta/SKILL.md",
            "---\nname: beta\ndescription: b\n---\n# Beta body",
        );
        tmp.write("skills/shared/RATING.md", "rating doc");
        tmp.write(
            "outside.md",
            "outside the skills folder but inside the skills root",
        );
        tmp
    }

    // --- frontmatter ------------------------------------------------------

    #[test]
    fn frontmatter_variants() {
        let cases: &[(&str, Option<&str>, Option<&str>, &str)] = &[
            // 普通标量
            (
                "---\nname: a\ndescription: plain value\n---\nbody",
                Some("a"),
                Some("plain value"),
                "body",
            ),
            // 折叠块
            (
                "---\nname: a\ndescription: >-\n  line one\n  line two\n---\nbody",
                Some("a"),
                Some("line one line two"),
                "body",
            ),
            // 字面块 + chomping 指示符 + 块内空行；键的顺序无所谓
            (
                "---\ndescription: |+\n  line one\n\n  line two\nname: a\n---\nbody",
                Some("a"),
                Some("line one line two"),
                "body",
            ),
            // 单引号（'' 转义）与双引号（\" 转义）
            (
                "---\nname: 'quoted ''name'''\ndescription: \"say \\\"hi\\\" now\"\n---\nbody",
                Some("quoted 'name'"),
                Some("say \"hi\" now"),
                "body",
            ),
            // 行尾注释
            (
                "---\n# a comment\nname: n # trailing comment\ndescription: d\n---\nbody",
                Some("n"),
                Some("d"),
                "body",
            ),
            // 冒号后换行的普通标量、缩进续行
            (
                "---\ndescription:\n  some text\n  more text\nname: a\n  continued here\n---\nbody",
                Some("a continued here"),
                Some("some text more text"),
                "body",
            ),
            // 其余键、嵌套映射 / 序列、含冒号的值都不干扰
            (
                "---\nmetadata:\n  author: x\n  tags:\n    - a\n    - b\nname: n\ndescription: d\nallowed-tools: Bash(git status:*)\n---\nbody",
                Some("n"),
                Some("d"),
                "body",
            ),
            // 块标量里的「冒号 + 空格」只是正文
            (
                "---\ndescription: >-\n  decide: white-box or black-box\nname: a\n---\nbody",
                Some("a"),
                Some("decide: white-box or black-box"),
                "body",
            ),
            // 分隔符带尾随空格、分隔符后的空行
            (
                "--- \n\nname: a\n\ndescription: d\n\n---\nbody",
                Some("a"),
                Some("d"),
                "body",
            ),
            // 开头的空行
            (
                "\n\n---\nname: a\ndescription: d\n---\nbody",
                Some("a"),
                Some("d"),
                "body",
            ),
            // 中文、全角空格与不间断空格归一成半角空格
            (
                "---\nname: 中文技能\ndescription: >-\n  代码审计\u{3000}白盒\n  黑盒\u{a0}渗透\n---\nbody",
                Some("中文技能"),
                Some("代码审计 白盒 黑盒 渗透"),
                "body",
            ),
            // 缺 name / 缺 description
            ("---\ndescription: only d\n---\nbody", None, Some("only d"), "body"),
            ("---\nname: only-n\n---\nbody", Some("only-n"), None, "body"),
            ("---\nmetadata:\n  author: x\n---\nbody", None, None, "body"),
            // 有嵌套结构的键不会被当成空描述
            ("---\ndescription:\n  type: nested\n---\nbody", None, None, "body"),
        ];
        for (text, name, description, body) in cases {
            let fm = parse_frontmatter(text);
            assert_eq!(fm.name.as_deref(), *name, "name of {text:?}");
            assert_eq!(
                fm.description.as_deref(),
                *description,
                "description of {text:?}"
            );
            assert_eq!(&text[fm.body_start..], *body, "body of {text:?}");
        }
    }

    #[test]
    fn frontmatter_line_endings_and_bom() {
        let fm = parse_frontmatter("\u{feff}---\r\nname: a\r\ndescription: crlf\r\n---\r\nbody");
        assert_eq!(fm.name.as_deref(), Some("a"));
        assert_eq!(fm.description.as_deref(), Some("crlf"));
        // 偏移相对含 BOM 的原文。
        assert_eq!(
            &"\u{feff}---\r\nname: a\r\ndescription: crlf\r\n---\r\nbody"[fm.body_start..],
            "body"
        );
    }

    #[test]
    fn frontmatter_absent_or_broken() {
        for text in [
            "# Just a title\nbody text",
            "",
            "---",
            "---\nname: a\ndescription: unclosed",
            "text before\n---\nname: a\n---\n",
        ] {
            assert_eq!(parse_frontmatter(text), Frontmatter::default(), "{text:?}");
        }
    }

    #[test]
    fn description_is_capped() {
        let long = "x".repeat(MAX_FIELD_CHARS + 50);
        let text = format!("---\nname: a\ndescription: {long}\n---\nbody");
        let fm = parse_frontmatter(&text);
        assert_eq!(
            fm.description.as_deref().map(|d| d.len()),
            Some(MAX_FIELD_CHARS)
        );
        // 截断不影响正文偏移（偏移按原文算）。
        assert_eq!(&text[fm.body_start..], "body");
    }

    // --- 扫描 ---------------------------------------------------------------

    #[test]
    fn scan_bundle_layout() {
        let tmp = bundle();
        // 文件名大小写不敏感；frontmatter name 与目录名不同时以 name 为准。
        tmp.write(
            "skills/lower-dir-name/skill.md",
            "---\nname: upper-name\ndescription: d\n---\n",
        );
        let report = scan_root(&tmp.root()).unwrap();
        assert_eq!(
            names(&report),
            ["alpha", "beta", "upper-name"],
            "{report:?}"
        );
        let alpha = report.skills.iter().find(|s| s.name == "alpha").unwrap();
        assert_eq!(alpha.description, "router skill");
        assert_eq!(alpha.rel_dir, "skills/alpha");
        assert_eq!(alpha.entry, "SKILL.md");
        let upper = report
            .skills
            .iter()
            .find(|s| s.name == "upper-name")
            .unwrap();
        assert_eq!(upper.entry, "skill.md");
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }

    #[test]
    fn scan_single_skill_and_flat_layouts() {
        // 单技能仓库：根目录本身是技能。
        let single = TempRoot::new();
        single.write(
            "SKILL.md",
            "---\nname: solo\ndescription: one skill\n---\nbody",
        );
        single.write("extra.md", "x");
        let report = scan_root(&single.root()).unwrap();
        assert_eq!(names(&report), ["solo"]);
        assert_eq!(report.skills[0].rel_dir, "");

        // ~/.claude/skills 布局：根的每个子目录一个技能，按名称排序。
        let flat = TempRoot::new();
        flat.write("zeta/SKILL.md", "---\nname: zeta\ndescription: z\n---\n");
        flat.write("alpha/SKILL.md", "---\nname: alpha\ndescription: a\n---\n");
        flat.write("README.md", "not a skill");
        let report = scan_root(&flat.root()).unwrap();
        assert_eq!(names(&report), ["alpha", "zeta"]);
        assert_eq!(report.skills[0].rel_dir, "alpha");
    }

    #[test]
    fn scan_ignores_noise_and_reports_problems() {
        let tmp = TempRoot::new();
        // 隐藏目录与 node_modules 不扫。
        tmp.write(".claude/skills/hidden/SKILL.md", "---\nname: hidden\n---\n");
        tmp.write(
            "node_modules/pkg/skills/x/SKILL.md",
            "---\nname: packaged\n---\n",
        );
        // 技能目录不再向下找：技能里内嵌的 SKILL.md 不单独算技能。
        tmp.write(
            "skills/outer/SKILL.md",
            "---\nname: outer\ndescription: d\n---\n",
        );
        tmp.write("skills/outer/inner/SKILL.md", "---\nname: inner\n---\n");
        // 超出最大深度（第 5 层）。
        tmp.write("a/b/c/d/e/SKILL.md", "---\nname: too-deep\n---\n");
        // 最大深度以内（第 4 层）能扫到。
        tmp.write("p/q/r/s/SKILL.md", "---\nname: deep-enough\n---\n");
        let report = scan_root(&tmp.root()).unwrap();
        assert_eq!(names(&report), ["deep-enough", "outer"], "{report:?}");

        // 缺 name：按目录名加载并提示。
        let tmp = TempRoot::new();
        tmp.write(
            "skills/noname/SKILL.md",
            "---\ndescription: no name here\n---\n",
        );
        let report = scan_root(&tmp.root()).unwrap();
        assert_eq!(names(&report), ["noname"]);
        assert_eq!(report.skills[0].description, "no name here");
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(
            report.warnings[0].contains("缺少 name"),
            "{:?}",
            report.warnings
        );

        // 重名：保留先找到的并提示。
        let tmp = TempRoot::new();
        tmp.write(
            "one/dup/SKILL.md",
            "---\nname: dup\ndescription: first\n---\n",
        );
        tmp.write(
            "two/dup/SKILL.md",
            "---\nname: dup\ndescription: second\n---\n",
        );
        let report = scan_root(&tmp.root()).unwrap();
        assert_eq!(names(&report), ["dup"]);
        assert_eq!(report.skills[0].rel_dir, "one/dup");
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
        assert!(report.warnings[0].contains("重复"), "{:?}", report.warnings);
    }

    #[test]
    fn scan_rejects_bad_root() {
        let tmp = TempRoot::new();
        assert!(scan_root("").unwrap_err().contains("绝对路径"));
        assert!(scan_root("  ").unwrap_err().contains("绝对路径"));
        assert!(scan_root("relative/path").unwrap_err().contains("绝对路径"));
        let missing = tmp.0.join("nope");
        assert!(scan_root(&missing.to_string_lossy())
            .unwrap_err()
            .contains("不存在"));
        // 指向的是文件而不是目录。
        tmp.write("a-file.md", "x");
        assert!(scan_root(&tmp.0.join("a-file.md").to_string_lossy())
            .unwrap_err()
            .contains("不是一个目录"));
    }

    // --- 加载 ---------------------------------------------------------------

    #[test]
    fn load_main_file_strips_frontmatter_and_lists_files() {
        let tmp = bundle();
        let root = tmp.root();
        let (skill, content) = load(&root, "alpha", None).unwrap();
        assert_eq!(skill.description, "router skill");
        assert_eq!(content.path, "SKILL.md");
        assert!(!content.truncated);
        assert!(content.content.starts_with("# Alpha"), "{content:?}");
        assert!(!content.content.contains("description"), "{content:?}");
        // 附带文件：递归列出、排序；主文件与隐藏文件不在列表里。
        assert_eq!(
            content.files,
            ["extra.md", "refs/deep.md", "scripts/run.sh"]
        );

        // 名称大小写不敏感兜底；空串 / 纯空白等同省略 file。
        assert!(load(&root, "ALPHA", None).is_ok());
        assert_eq!(load(&root, "alpha", Some("  ")).unwrap().1.path, "SKILL.md");

        // 首尾空白去除后的根目录同样可用。
        assert!(load(&format!("  {root}  "), "beta", None).is_ok());
    }

    #[test]
    fn load_companion_files() {
        let tmp = bundle();
        let root = tmp.root();
        let (_, c) = load(&root, "alpha", Some("./extra.md")).unwrap();
        assert_eq!(
            (c.path.as_str(), c.content.as_str()),
            ("./extra.md", "extra body")
        );
        assert!(c.files.is_empty(), "附带文件不再附带列表");
        let (_, c) = load(&root, "alpha", Some("refs/deep.md")).unwrap();
        assert_eq!(c.content, "deep body");
        // 同级共享资料、跨技能引用：正文里怎么写就怎么传。
        let (_, c) = load(&root, "alpha", Some("../shared/RATING.md")).unwrap();
        assert_eq!(c.content, "rating doc");
        let (skill, c) = load(&root, "alpha", Some("../beta/SKILL.md")).unwrap();
        assert_eq!(
            c.content, "# Beta body",
            "别的技能的 SKILL.md 同样去掉 frontmatter"
        );
        assert_eq!(skill.name, "alpha", "仍归属请求的技能");
        // 退到技能根目录为止：skills/alpha/../../outside.md 还在根目录内，可读。
        let (_, c) = load(&root, "alpha", Some("../../outside.md")).unwrap();
        assert_eq!(
            c.content,
            "outside the skills folder but inside the skills root"
        );
    }

    #[test]
    fn load_rejects_escape_and_bad_files() {
        let tmp = bundle();
        let root = tmp.root();
        // 退到技能根目录之后还要再退：拒绝。
        let mut escapes = vec!["../../../etc/passwd", "refs/../../../../x.md"];
        if cfg!(windows) {
            escapes.push("..\\..\\..\\x.md");
        }
        for rel in escapes {
            let err = load(&root, "alpha", Some(rel)).unwrap_err();
            assert!(err.contains("超出技能目录范围"), "{rel} → {err}");
        }
        // 绝对路径。
        let abs = if cfg!(windows) {
            "C:\\Windows\\win.ini"
        } else {
            "/etc/passwd"
        };
        let err = load(&root, "alpha", Some(abs)).unwrap_err();
        assert!(err.contains("不接受绝对路径"), "{err}");

        // 不存在的技能 / 文件 / 指向目录。
        let err = load(&root, "nope", None).unwrap_err();
        assert!(err.contains("没有名为「nope」"), "{err}");
        let err = load(&root, "alpha", Some("missing.md")).unwrap_err();
        assert!(err.contains("文件不存在"), "{err}");
        let err = load(&root, "alpha", Some("refs")).unwrap_err();
        assert!(err.contains("不是文件"), "{err}");

        // 二进制 / 非 UTF-8。
        fs::write(tmp.0.join("skills/alpha/bin.md"), b"a\0b").unwrap();
        let err = load(&root, "alpha", Some("bin.md")).unwrap_err();
        assert!(err.contains("二进制"), "{err}");
        fs::write(tmp.0.join("skills/alpha/gbk.md"), [0xd6, 0xd0, 0xce, 0xc4]).unwrap();
        let err = load(&root, "alpha", Some("gbk.md")).unwrap_err();
        assert!(err.contains("UTF-8"), "{err}");

        // 技能根目录本身不可用。
        let err = load(&tmp.0.join("nope").to_string_lossy(), "alpha", None).unwrap_err();
        assert!(err.contains("不存在"), "{err}");
    }

    #[test]
    fn load_truncates_oversized_file() {
        let tmp = TempRoot::new();
        tmp.write("big/SKILL.md", "---\nname: big\ndescription: b\n---\n");
        // 多字节字符结尾，验证截断落在字符边界上。
        tmp.write("big/huge.md", &"中".repeat(MAX_FILE_BYTES / 3 + 10));
        let (_, c) = load(&tmp.root(), "big", Some("huge.md")).unwrap();
        assert!(c.truncated);
        assert_eq!(c.content.chars().count(), MAX_FILE_BYTES / 3);
        assert!(c.content.ends_with('中'));
        // 刚好到上限的文件不算截断。
        tmp.write("big/edge.md", &"a".repeat(MAX_FILE_BYTES));
        let (_, c) = load(&tmp.root(), "big", Some("edge.md")).unwrap();
        assert!(!c.truncated);
        assert_eq!(c.content.len(), MAX_FILE_BYTES);
    }

    /// 加载结果的拼装：主文件带附带文件清单，附带文件不带；超长注明截断。
    #[test]
    fn format_loaded_output() {
        let skill = LocalSkill {
            name: "hack".into(),
            description: String::new(),
            rel_dir: "skills/hack".into(),
            entry: "SKILL.md".into(),
        };
        let main = SkillContent {
            content: "# body".into(),
            truncated: false,
            path: "SKILL.md".into(),
            files: vec!["RED_TEAM.md".into(), "refs/x.md".into()],
        };
        assert_eq!(
            format_loaded(&skill, &main, true),
            "技能「hack」完整内容如下（本地技能 skills/hack/SKILL.md）：\n# body\n\n---\n\
             该技能目录内还有以下文件，需要时继续调用 load_skill（name 仍传「hack」，\
file 传相对路径）：\n- RED_TEAM.md\n- refs/x.md"
        );
        let file = SkillContent {
            content: "x".into(),
            truncated: true,
            path: "../shared/RATING.md".into(),
            files: Vec::new(),
        };
        assert_eq!(
            format_loaded(&skill, &file, false),
            "本地技能「hack」的附带文件 ../shared/RATING.md 内容如下：\n\
             x\n\n[文件过长，只加载了开头部分]"
        );
        // 根目录本身就是技能：位置只显示主文件名。
        let root_skill = LocalSkill {
            rel_dir: String::new(),
            ..skill.clone()
        };
        assert!(format_loaded(&root_skill, &main, true)
            .starts_with("技能「hack」完整内容如下（本地技能 SKILL.md）："));
    }

    /// 建目录链接：Windows 用 junction（不需要管理员权限），Unix 用符号链接。
    /// 失败返回 false（环境不允许建链接时跳过对应的断言）。
    fn link_dir(target: &Path, link: &Path) -> bool {
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        #[cfg(windows)]
        {
            // mklink 把 `/` 当开关：路径里的正斜杠必须换成反斜杠。
            let link = link.to_string_lossy().replace('/', "\\");
            let target = target.to_string_lossy().replace('/', "\\");
            let out = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output();
            match out {
                Ok(out) if out.status.success() => true,
                // mklink 的输出是系统代码页（中文 Windows 为 GBK），按有损解码只为排障。
                other => {
                    let (status, stderr) = match other {
                        Ok(out) => (out.status.to_string(), out.stderr),
                        Err(e) => (e.to_string(), Vec::new()),
                    };
                    eprintln!(
                        "mklink 失败（{status}）：{}",
                        String::from_utf8_lossy(&stderr).trim()
                    );
                    false
                }
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    /// 链接进来的技能目录可用（install.sh 的软链安装方式）；链接指向技能目录之外时，
    /// 只能读到该技能目录自身的文件，顺着链接再往外走被拒绝。
    #[test]
    fn linked_directories() {
        let tmp = TempRoot::new();
        let outside = tmp.dir("outside");
        fs::write(
            outside.join("SKILL.md"),
            "---\nname: linked\ndescription: via link\n---\nlinked body",
        )
        .unwrap();
        fs::write(outside.join("notes.md"), "linked notes").unwrap();
        let secret = tmp.dir("secret");
        fs::write(secret.join("secret.md"), "secret").unwrap();
        let root = tmp.dir("root");
        let root = root.to_string_lossy().into_owned();
        tmp.write(
            "root/skills/alpha/SKILL.md",
            "---\nname: alpha\ndescription: a\n---\n",
        );
        if !link_dir(&outside, &tmp.0.join("root/skills/linked"))
            || !link_dir(&secret, &tmp.0.join("root/skills/alpha/escape"))
            || !link_dir(&secret, &tmp.0.join("root/skills/to-secret"))
        {
            eprintln!("当前环境无法创建目录链接，跳过链接相关断言");
            return;
        }

        let report = scan_root(&root).unwrap();
        assert_eq!(names(&report), ["alpha", "linked"], "{report:?}");
        let (_, c) = load(&root, "linked", None).unwrap();
        assert_eq!(c.content, "linked body");
        let (_, c) = load(&root, "linked", Some("notes.md")).unwrap();
        assert_eq!(c.content, "linked notes");

        // 链接指向技能根目录之外：经由它读到的文件既不在根目录内，也不在本技能
        // 目录内——拒绝。对 linked 技能来说，边界是它自己的目录（outside）。
        for (skill, file) in [
            ("alpha", "escape/secret.md"),
            ("alpha", "../to-secret/secret.md"),
            ("linked", "../to-secret/secret.md"),
        ] {
            let err = load(&root, skill, Some(file)).unwrap_err();
            assert!(err.contains("超出技能目录范围"), "{skill}/{file} → {err}");
        }
    }
}
