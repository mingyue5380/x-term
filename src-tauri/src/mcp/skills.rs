//! MCP 服务端上的本地技能：把「设置 › AI › 技能」配置的本地技能库（Agent Skills
//! 格式）开放给连接本服务的外部 MCP 客户端。技能目录的扫描、读取与沙箱都复用
//! AI 助手那一份实现（[`crate::ai::local_skills`]），两边看到的技能完全一致。
//!
//! MCP 规范没有专门的「技能」能力，这里用三种既有原语各给一个入口，对应不同
//! 客户端的使用方式（渐进式加载：目录 → 正文 → 附带文件）：
//! - **工具**（所有客户端都支持，模型自主按需加载）：`list_skills`（技能目录：
//!   名称 + 描述）→ `load_skill(name, file?)`（`SKILL.md` 正文 / 附带文件）。
//! - **资源**（客户端里由用户 `@` 引用，正文直接进上下文）：
//!   `xterm://skill/<技能名>`（主文件）、`xterm://skill/<技能名>/<附带文件路径>`。
//! - **提示词**（支持的客户端里显示为斜杠命令，一条命令对应一个技能）：
//!   `prompts/get` 返回以技能正文为内容的一条 user 消息。
//! - `initialize` 应答里的 `instructions` 提示客户端模型：动手前先 `list_skills`。
//!
//! 每个 MCP 实例可单独开关（[`set_exposes`] / [`exposes`]，配置项 `exposeSkills`）：
//! 关闭后工具列表里没有技能工具、不声明资源 / 提示词能力，相关方法按「方法不存在」
//! 回应。
//!
//! # 安全
//! - 技能文件只读，且受技能根目录沙箱约束，读取不需要人工确认（与 `list_files`
//!   等只读工具一致），但照常进执行日志与审计。
//! - 监听地址对外（0.0.0.0 / 局域网）时，持 token 的客户端都能读到技能目录里的
//!   文本文件——不想让某个实例暴露，就在 MCP 页关掉它的「暴露本地技能」。

use std::collections::HashMap;

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Value};

use crate::ai::local_skills::{self, LocalSkill, ScanReport, SkillContent};
use crate::error::{AppError, AppResult};
use crate::mcp::approval::McpKind;
use crate::state::AppState;

/// 技能文件的磁盘 IO（目录遍历 / 读取）最长等待。技能目录可能在网络盘 / 已断开的
/// 盘上，不设上限会让服务端的并发调用许可被占死。
const IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// 技能资源的 URI 前缀：`xterm://skill/<技能名>[/<附带文件路径>]`。
pub const RESOURCE_URI_PREFIX: &str = "xterm://skill/";

/// 资源 URI 路径里**不**编码的字节：非保留字符（字母 / 数字 / `-._~`）与分隔符 `/`；
/// 其余（空白、中文、`#` `%` `?` …）一律百分号编码，保证 URI 合法且能无损还原。
const URI_PATH_SAFE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/');

/// JSON-RPC 错误码：资源 / 提示词不存在（MCP 规范为这两类错误预留的 -32002）。
pub const RPC_NOT_FOUND: i64 = -32002;

/// 没配置技能目录时回给客户端的说明（让模型转告用户去哪里配置）。
const NOT_CONFIGURED: &str =
    "X-Term 未配置本地技能目录：请到 X-Term 的「设置 › AI › 技能」选择技能目录";

// ===========================================================================
// 开关
// ===========================================================================

/// 各 MCP 实例是否对外暴露本地技能。与运行模式一样由「保存配置」即时更新，无需
/// 重启服务；客户端缓存的工具列表要等它重新拉取（重连）。
static EXPOSE_SKILLS: Lazy<Mutex<HashMap<McpKind, bool>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// 设置指定 kind 是否对外暴露本地技能（由 commands::mcp 的启动 / 保存配置调用）。
pub fn set_exposes(kind: McpKind, enabled: bool) {
    EXPOSE_SKILLS.lock().insert(kind, enabled);
}

/// 指定 kind 当前是否对外暴露本地技能（尚未加载过该实例的配置时按默认值：暴露）。
pub fn exposes(kind: McpKind) -> bool {
    EXPOSE_SKILLS.lock().get(&kind).copied().unwrap_or(true)
}

// ===========================================================================
// 技能目录访问（阻塞线程池）
// ===========================================================================

/// 设置里的本地技能目录；未配置为 None。
fn skills_dir(state: &AppState) -> Option<String> {
    let dir = crate::config::settings_load_inner(state)
        .ok()?
        .ai
        .local_skills_dir;
    let dir = dir.trim().to_string();
    (!dir.is_empty()).then_some(dir)
}

/// 在阻塞线程池里执行技能目录的 IO，并限制最长等待（见 [`IO_TIMEOUT`]）。
/// 三种失败各给一句说明：超时 / 阻塞任务异常退出（panic 等）/ IO 自身报错。
async fn blocking_io<T>(
    what: &str,
    run: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String>
where
    T: Send + 'static,
{
    match tokio::time::timeout(IO_TIMEOUT, tokio::task::spawn_blocking(run)).await {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => Err(format!("{what}任务异常结束: {e}")),
        Err(_) => Err(format!("{what}超时")),
    }
}

/// 扫描技能根目录 `dir`。
async fn scan(dir: String) -> Result<ScanReport, String> {
    blocking_io("读取技能目录", move || local_skills::scan_root(&dir)).await
}

/// 加载技能 `name` 的一个文件（`file` 为空取主文件）。
async fn load(
    dir: String,
    name: String,
    file: Option<String>,
) -> Result<(LocalSkill, SkillContent), String> {
    blocking_io("读取技能文件", move || {
        local_skills::load(&dir, &name, file.as_deref())
    })
    .await
}

// ===========================================================================
// 工具：list_skills / load_skill
// ===========================================================================

/// 两个技能工具的定义（各 kind、各资源模式下都追加在实例自身的工具后面）。
pub fn tool_defs() -> Vec<Value> {
    vec![
        json!({
            "name": "list_skills",
            "description": "列出 X-Term 本地技能库里的技能目录（每个技能：名称 + 描述）。\
        技能是 X-Term 所在主机上按 Agent Skills 格式存放的任务指南（如安全审计、故障处置流程）。\
        开始一项任务前，如果任务可能落在某个技能的范围内，先调用本工具查看目录（技能很多时可用 query 过滤），\
        再对命中的技能调用 load_skill 加载完整内容并按其执行。只读操作，无需人工确认。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "可选。按技能名 / 描述过滤的关键字（不区分大小写的子串匹配）；省略则列出全部"
                    }
                },
                "required": []
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        }),
        json!({
            "name": "load_skill",
            "description": "加载一条本地技能的完整内容。name 必须与 list_skills 给出的技能名完全一致。\
        省略 file 时返回技能主文件（SKILL.md）的正文，以及该技能目录内附带文件的清单；\
        file 用于读取附带文件，路径相对该技能的目录——技能正文里以 ./ 或 ../ 开头的相对路径\
        （如 ./RED_TEAM.md、../shared/SEVERITY_RATING.md、../别的技能/SKILL.md）按原样传入即可。\
        加载后按技能内容执行；只加载与当前任务相关的技能。只读操作，无需人工确认。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "技能名（与 list_skills 给出的名称完全一致）"
                    },
                    "file": {
                        "type": "string",
                        "description": "可选。技能附带文件的路径，相对该技能的目录；省略时加载主文件 SKILL.md"
                    }
                },
                "required": ["name"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false }
        }),
    ]
}

/// `list_skills` 工具的输出：技能目录（纯函数，便于测试）。
pub(crate) fn format_catalog(report: &ScanReport, query: Option<&str>) -> String {
    if report.skills.is_empty() {
        return "本地技能目录里没有找到技能（每个技能是一个含 SKILL.md 的目录）。\
请告知用户检查 X-Term「设置 › AI › 技能」里的技能目录"
            .into();
    }
    let query = query.map(str::trim).filter(|q| !q.is_empty());
    let needle = query.map(str::to_lowercase);
    let matched: Vec<&LocalSkill> = report
        .skills
        .iter()
        .filter(|s| match &needle {
            None => true,
            Some(q) => {
                s.name.to_lowercase().contains(q) || s.description.to_lowercase().contains(q)
            }
        })
        .collect();
    let mut out = match query {
        Some(q) => format!(
            "本地技能库共 {} 个技能，名称或描述匹配「{q}」的有 {} 个",
            report.skills.len(),
            matched.len()
        ),
        None => format!("本地技能库共 {} 个技能", report.skills.len()),
    };
    out.push_str(
        "（每条：技能名：描述）。任务与某条技能相符时，调用 load_skill（name 传技能名）\
加载完整内容并按其执行；技能的附带文件用 load_skill 的 file 参数读取。\n",
    );
    for s in &matched {
        let description = if s.description.is_empty() {
            "（无描述）"
        } else {
            s.description.as_str()
        };
        out.push_str(&format!("- {}：{}\n", s.name, description));
    }
    if query.is_some() && matched.is_empty() {
        out.push_str("没有匹配的技能。可以去掉 query 列出全部技能，或换个关键词再试。");
    }
    if !report.warnings.is_empty() {
        out.push_str("\n扫描提示（不影响使用）：\n");
        for w in &report.warnings {
            out.push_str(&format!("- {w}\n"));
        }
    }
    out
}

/// `list_skills` / `load_skill` 工具在技能根目录 `dir` 上的执行（只读；返回给模型的文本）。
async fn call_tool_in(dir: &str, name: &str, arguments: &Value) -> AppResult<String> {
    match name {
        "list_skills" => {
            let query = arguments.get("query").and_then(Value::as_str);
            let report = scan(dir.to_string())
                .await
                .map_err(AppError::InvalidInput)?;
            Ok(format_catalog(&report, query))
        }
        "load_skill" => {
            let skill_name = arguments
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .ok_or_else(|| {
                    AppError::InvalidInput(
                        "load_skill 缺少 name 参数（技能名，与 list_skills 给出的名称一致）".into(),
                    )
                })?;
            let file = arguments
                .get("file")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|f| !f.is_empty())
                .map(str::to_string);
            let (skill, content) = load(dir.to_string(), skill_name.to_string(), file.clone())
                .await
                .map_err(AppError::InvalidInput)?;
            Ok(local_skills::format_loaded(
                &skill,
                &content,
                file.is_none(),
            ))
        }
        other => Err(AppError::InvalidInput(format!("未知的技能工具: {other}"))),
    }
}

/// `list_skills` / `load_skill` 工具的执行（技能目录取自设置；未配置时报错）。
pub async fn call_tool(state: &AppState, name: &str, arguments: &Value) -> AppResult<String> {
    match skills_dir(state) {
        None => Err(AppError::InvalidInput(NOT_CONFIGURED.into())),
        Some(dir) => call_tool_in(&dir, name, arguments).await,
    }
}

/// 审计 / 执行日志里记的「输出」：读取类方法取回给客户端的正文，清单类方法只记条数。
pub fn audit_output(result: &Value) -> String {
    // contents[]（资源）的正文在 text，messages[]（提示词）的在 content.text。
    let texts = |key: &str| -> Option<String> {
        result
            .get(key)?
            .as_array()?
            .iter()
            .try_fold(String::new(), |mut acc, item| {
                let text = item
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| item.pointer("/content/text").and_then(Value::as_str))?;
                if !acc.is_empty() {
                    acc.push('\n');
                }
                acc.push_str(text);
                Some(acc)
            })
    };
    if let Some(text) = texts("contents").or_else(|| texts("messages")) {
        return text;
    }
    result
        .as_object()
        .and_then(|obj| obj.values().next())
        .and_then(Value::as_array)
        .map(|items| format!("{} 项", items.len()))
        .unwrap_or_else(|| result.to_string())
}

// ===========================================================================
// 资源：xterm://skill/<技能名>[/<附带文件路径>]
// ===========================================================================

/// 技能资源的 URI。`file` 为附带文件相对技能目录的路径。
pub fn resource_uri(skill: &str, file: Option<&str>) -> String {
    let mut uri = format!(
        "{}{}",
        RESOURCE_URI_PREFIX,
        utf8_percent_encode(skill, URI_PATH_SAFE)
    );
    if let Some(file) = file {
        uri.push('/');
        uri.push_str(&utf8_percent_encode(file, URI_PATH_SAFE).to_string());
    }
    uri
}

/// 解析技能资源的 URI →（技能名, 附带文件路径）。不是技能资源的 URI 返回 None。
pub fn parse_resource_uri(uri: &str) -> Option<(String, Option<String>)> {
    let rest = uri.strip_prefix(RESOURCE_URI_PREFIX)?;
    let (name, file) = match rest.split_once('/') {
        Some((name, file)) => (name, Some(file)),
        None => (rest, None),
    };
    let decode = |s: &str| {
        percent_decode_str(s)
            .decode_utf8()
            .ok()
            .map(|c| c.trim().to_string())
    };
    let name = decode(name)?;
    if name.is_empty() {
        return None;
    }
    let file = file.and_then(decode).filter(|f| !f.is_empty());
    Some((name, file))
}

/// 技能主文件作为资源 / 提示词返回给客户端的正文：`SKILL.md` 正文 + 附带文件清单
/// （带上各自的资源 URI——客户端模型不靠工具也能顺着读到）。
fn main_with_file_links(skill: &LocalSkill, content: &SkillContent) -> String {
    let mut out = content.content.clone();
    if content.truncated {
        out.push_str("\n\n[文件过长，只加载了开头部分]");
    }
    if !content.files.is_empty() {
        out.push_str("\n\n---\n该技能目录内的附带文件（→ 后为资源 URI；也可用 load_skill 的 file 参数读取）：\n");
        for file in &content.files {
            out.push_str(&format!(
                "- {} → {}\n",
                file,
                resource_uri(&skill.name, Some(file))
            ));
        }
    }
    out
}

/// `resources/list` 的条目（纯函数）：每个技能一条，指向它的主文件。
pub(crate) fn resources_from(report: &ScanReport) -> Vec<Value> {
    report
        .skills
        .iter()
        .map(|s| {
            let mut resource = json!({
                "uri": resource_uri(&s.name, None),
                "name": s.name,
                "mimeType": "text/markdown"
            });
            if !s.description.is_empty() {
                resource["description"] = Value::String(s.description.clone());
            }
            resource
        })
        .collect()
}

/// `resources/templates/list` 的条目：附带文件用 URI 模板按需构造。
pub fn resource_templates() -> Vec<Value> {
    vec![json!({
        "uriTemplate": format!("{RESOURCE_URI_PREFIX}{{name}}/{{path}}"),
        "name": "本地技能的附带文件",
        "description": "某个本地技能目录内的附带文件。name 为技能名（见资源列表 / list_skills），\
    path 为相对该技能目录的路径，可含 /（如 references/x.md）。",
        "mimeType": "text/markdown"
    })]
}

/// `resources/list` 在技能根目录 `dir` 上的条目。目录不可用时返回空清单（不因此
/// 打断客户端连接，问题在 X-Term 设置页可见）。
async fn resources_list_in(dir: &str) -> Result<Vec<Value>, String> {
    let report = match scan(dir.to_string()).await {
        Ok(report) => report,
        Err(e) => {
            log::warn!("[mcp] resources/list 读不到技能目录：{e}");
            return Ok(Vec::new());
        }
    };
    Ok(resources_from(&report))
}

/// `resources/list`（技能目录取自设置；未配置 / 不可用都返回空清单）。
pub async fn resources_list(state: &AppState) -> Result<Vec<Value>, String> {
    match skills_dir(state) {
        None => Ok(Vec::new()),
        Some(dir) => resources_list_in(&dir).await,
    }
}

/// `resources/read` 在技能根目录 `dir` 上的执行。URI 不认识 / 技能或文件不存在 /
/// 越界都按「资源不存在」报错（说明里带原因）。
async fn resources_read_in(dir: &str, uri: &str) -> Result<Value, String> {
    let (name, file) = parse_resource_uri(uri).ok_or_else(|| {
        format!("未知的资源 URI: {uri}（技能资源的写法是 xterm://skill/<技能名>[/<附带文件路径>]）")
    })?;
    let (skill, content) = load(dir.to_string(), name, file.clone()).await?;
    let text = if file.is_none() {
        main_with_file_links(&skill, &content)
    } else {
        content.content
    };
    Ok(json!({
        "contents": [{ "uri": uri, "mimeType": "text/markdown", "text": text }]
    }))
}

/// `resources/read`（技能目录取自设置；未配置时报错）。
pub async fn resources_read(state: &AppState, uri: &str) -> Result<Value, String> {
    let dir = skills_dir(state).ok_or_else(|| NOT_CONFIGURED.to_string())?;
    resources_read_in(&dir, uri).await
}

// ===========================================================================
// 提示词：一条技能 = 一条斜杠命令
// ===========================================================================

/// `prompts/list` 的条目（纯函数）：每个技能一条，名字就是技能名。
pub(crate) fn prompts_from(report: &ScanReport) -> Vec<Value> {
    report
        .skills
        .iter()
        .map(|s| {
            let mut prompt = json!({ "name": s.name });
            if !s.description.is_empty() {
                prompt["description"] = Value::String(s.description.clone());
            }
            prompt
        })
        .collect()
}

/// `prompts/list` 在技能根目录 `dir` 上的条目（目录不可用时同 [`resources_list_in`]）。
async fn prompts_list_in(dir: &str) -> Result<Vec<Value>, String> {
    let report = match scan(dir.to_string()).await {
        Ok(report) => report,
        Err(e) => {
            log::warn!("[mcp] prompts/list 读不到技能目录：{e}");
            return Ok(Vec::new());
        }
    };
    Ok(prompts_from(&report))
}

/// `prompts/list`（技能目录取自设置；未配置 / 不可用都返回空清单）。
pub async fn prompts_list(state: &AppState) -> Result<Vec<Value>, String> {
    match skills_dir(state) {
        None => Ok(Vec::new()),
        Some(dir) => prompts_list_in(&dir).await,
    }
}

/// `prompts/get` 在技能根目录 `dir` 上的执行：返回以技能正文为内容的一条 user 消息。
async fn prompts_get_in(dir: &str, name: &str) -> Result<Value, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("prompts/get 缺少 name（技能名，见 prompts/list）".into());
    }
    let (skill, content) = load(dir.to_string(), name.to_string(), None).await?;
    Ok(json!({
        "description": if skill.description.is_empty() {
            format!("本地技能「{}」", skill.name)
        } else {
            skill.description.clone()
        },
        "messages": [{
            "role": "user",
            "content": {
                "type": "text",
                "text": format!(
                    "以下是本地技能「{}」的内容，请按其执行：\n\n{}",
                    skill.name,
                    main_with_file_links(&skill, &content)
                )
            }
        }]
    }))
}

/// `prompts/get`（技能目录取自设置；未配置时报错）。
pub async fn prompts_get(state: &AppState, name: &str) -> Result<Value, String> {
    let dir = skills_dir(state).ok_or_else(|| NOT_CONFIGURED.to_string())?;
    prompts_get_in(&dir, name).await
}

// ===========================================================================
// initialize：能力声明与使用说明
// ===========================================================================

/// `initialize` 应答里追加的能力声明（技能未开放时不追加）。
pub fn capabilities() -> Value {
    json!({ "resources": {}, "prompts": {} })
}

/// `initialize` 应答里的 `instructions` 在技能根目录 `dir` 上的内容：技能库为空、
/// 目录不可用时不返回（没有东西可介绍）。
async fn instructions_in(dir: &str) -> Option<String> {
    let report = scan(dir.to_string()).await.ok()?;
    if report.skills.is_empty() {
        return None;
    }
    Some(format!(
        "本地技能：X-Term 在本服务上提供了 {} 个本地技能（任务指南，Agent Skills 格式）。\
开始任务前，如果任务可能落在某个技能的范围内，先用 list_skills 查看技能目录（技能很多时传 query 过滤），\
再用 load_skill 加载命中技能的完整内容并按其执行；技能正文里引用的附带文件，\
用 load_skill 的 file 参数按原样传入相对路径读取。只加载与当前任务相关的技能。",
        report.skills.len()
    ))
}

/// `initialize` 应答里的 `instructions`（技能目录取自设置）：告诉客户端模型有技能库、
/// 怎么用。
pub async fn instructions(state: &AppState) -> Option<String> {
    instructions_in(&skills_dir(state)?).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_report() -> ScanReport {
        ScanReport {
            skills: vec![
                LocalSkill {
                    name: "hack".into(),
                    description: "黑盒总路由".into(),
                    rel_dir: "skills/hack".into(),
                    entry: "SKILL.md".into(),
                },
                LocalSkill {
                    name: "php-audit-pipeline".into(),
                    description: "PHP 白盒流水线".into(),
                    rel_dir: "skills/php-audit-pipeline".into(),
                    entry: "SKILL.md".into(),
                },
                LocalSkill {
                    name: "no-desc".into(),
                    description: String::new(),
                    rel_dir: "skills/no-desc".into(),
                    entry: "SKILL.md".into(),
                },
            ],
            warnings: vec!["技能「x」重复出现".into()],
        }
    }

    // --- 纯函数 ---------------------------------------------------------------

    /// 两个工具：名称、必填参数、只读注解齐备，不带任何依赖绑定目标的参数。
    #[test]
    fn tool_defs_shape() {
        let defs = tool_defs();
        let names: Vec<&str> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["list_skills", "load_skill"]);
        let list = &defs[0];
        assert_eq!(list["inputSchema"]["required"], json!([]));
        assert!(list["inputSchema"]["properties"].get("query").is_some());
        let load = &defs[1];
        assert_eq!(load["inputSchema"]["required"], json!(["name"]));
        assert!(load["inputSchema"]["properties"].get("file").is_some());
        for d in &defs {
            assert_eq!(d["annotations"]["readOnlyHint"], json!(true));
            // 与 kind / 资源模式无关：不应出现 target / host / sessionId 这类参数。
            let props = d["inputSchema"]["properties"].as_object().unwrap();
            for key in [
                "target",
                "host",
                "port",
                "username",
                "password",
                "sessionId",
            ] {
                assert!(!props.contains_key(key), "{key} 不应出现在 {}", d["name"]);
            }
        }
    }

    #[test]
    fn catalog_lists_and_filters() {
        let report = sample_report();
        let all = format_catalog(&report, None);
        assert!(all.starts_with("本地技能库共 3 个技能"), "{all}");
        assert!(all.contains("- hack：黑盒总路由\n"));
        assert!(all.contains("- php-audit-pipeline：PHP 白盒流水线\n"));
        // 没有描述的技能也要列出来。
        assert!(all.contains("- no-desc：（无描述）\n"));
        // 扫描提示附在末尾。
        assert!(all.contains("扫描提示（不影响使用）：\n- 技能「x」重复出现\n"));

        // query：不区分大小写，匹配名称或描述；纯空白等同不传。
        let hit = format_catalog(&report, Some("PHP"));
        assert!(
            hit.starts_with("本地技能库共 3 个技能，名称或描述匹配「PHP」的有 1 个"),
            "{hit}"
        );
        assert!(hit.contains("php-audit-pipeline"));
        assert!(!hit.contains("- hack："));
        assert_eq!(format_catalog(&report, Some("   ")), all);

        // 没有命中 / 技能库为空。
        let miss = format_catalog(&report, Some("nope"));
        assert!(
            miss.contains("有 0 个") && miss.contains("没有匹配的技能"),
            "{miss}"
        );
        let empty = ScanReport::default();
        assert!(format_catalog(&empty, None).contains("没有找到技能"));
    }

    /// 资源 URI：技能名 / 文件路径里的空白与中文百分号编码，解析时无损还原。
    #[test]
    fn resource_uri_round_trip() {
        assert_eq!(resource_uri("hack", None), "xterm://skill/hack");
        assert_eq!(
            resource_uri("hack", Some("refs/deep.md")),
            "xterm://skill/hack/refs/deep.md"
        );
        // 中文按 UTF-8 逐字节编码，空格是 %20；分隔符 / 保留。
        let uri = resource_uri("中文技能", Some("参考资料/第 一 篇.md"));
        assert!(uri.starts_with("xterm://skill/%E4%B8%AD%E6%96%87"), "{uri}");
        assert!(
            uri.ends_with("/%E7%AC%AC%20%E4%B8%80%20%E7%AF%87.md"),
            "{uri}"
        );
        assert_eq!(
            parse_resource_uri(&uri).unwrap(),
            (
                "中文技能".to_string(),
                Some("参考资料/第 一 篇.md".to_string())
            )
        );
        assert_eq!(
            parse_resource_uri("xterm://skill/hack").unwrap(),
            ("hack".to_string(), None)
        );
        assert_eq!(
            parse_resource_uri("xterm://skill/hack/RED_TEAM.md").unwrap(),
            ("hack".to_string(), Some("RED_TEAM.md".to_string()))
        );
        // 文件路径为空（末尾多一个 /）等同主文件。
        assert_eq!(
            parse_resource_uri("xterm://skill/hack/").unwrap(),
            ("hack".to_string(), None)
        );
        // 不是技能资源的 URI、技能名为空、编码坏了：都认不出。
        for bad in [
            "https://example.com/x.md",
            "file:///C:/x.md",
            "xterm://skills/hack",
            "xterm://skill/",
            "xterm://skill/%FF",
        ] {
            assert!(parse_resource_uri(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn lists_built_from_report() {
        let report = sample_report();
        let resources = resources_from(&report);
        assert_eq!(resources.len(), 3);
        assert_eq!(
            resources[0],
            json!({
                "uri": "xterm://skill/hack",
                "name": "hack",
                "description": "黑盒总路由",
                "mimeType": "text/markdown"
            })
        );
        // 没有描述的技能不带 description 字段。
        assert!(resources[2].get("description").is_none());
        assert_eq!(resources[2]["uri"], "xterm://skill/no-desc");

        let prompts = prompts_from(&report);
        assert_eq!(
            prompts[0],
            json!({ "name": "hack", "description": "黑盒总路由" })
        );
        assert_eq!(prompts[2], json!({ "name": "no-desc" }));

        let templates = resource_templates();
        assert_eq!(templates[0]["uriTemplate"], "xterm://skill/{name}/{path}");
    }

    /// 审计输出：读取类取正文，清单类只记条数。
    #[test]
    fn audit_output_extracts_text() {
        let read = json!({ "contents": [{ "uri": "u", "text": "# body" }] });
        assert_eq!(audit_output(&read), "# body");
        let prompt = json!({ "messages": [
            { "role": "user", "content": { "type": "text", "text": "a" } },
            { "role": "assistant", "content": { "type": "text", "text": "b" } }
        ] });
        assert_eq!(audit_output(&prompt), "a\nb");
        let list = json!({ "resources": [{}, {}, {}] });
        assert_eq!(audit_output(&list), "3 项");
        assert_eq!(audit_output(&json!({ "prompts": [] })), "0 项");
    }

    /// 开关：默认暴露；保存配置后立即反映（同一个进程内的全局状态，只用一个 kind
    /// 以免与其它测试互相干扰）。
    #[test]
    fn exposes_switch_is_immediate() {
        let kind = McpKind::File;
        set_exposes(kind, false);
        assert!(!exposes(kind));
        set_exposes(kind, true);
        assert!(exposes(kind));
    }

    /// 能力声明与 `serverInfo` 无关的固定形状。
    #[test]
    fn capabilities_declare_resources_and_prompts() {
        assert_eq!(capabilities(), json!({ "resources": {}, "prompts": {} }));
    }

    // --- 执行路径（临时技能库 + 阻塞线程池） ---------------------------------

    /// 测试用临时技能库：技能集合仓库的布局（`<仓库>/skills/<技能>`）加一份同级共享
    /// 资料。`root()` 是传给各 `*_in` 函数的技能根目录。
    struct TempBundle(std::path::PathBuf);

    impl TempBundle {
        fn new() -> Self {
            let base = std::env::temp_dir()
                .join(format!("xterm-mcp-skills-test-{}", uuid::Uuid::new_v4()));
            let write = |rel: &str, content: &str| {
                let path = base.join("sec-audit-skills").join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, content).unwrap();
            };
            write(
                "skills/alpha/SKILL.md",
                "---\nname: alpha\ndescription: >-\n  router skill\n---\n# Alpha\n\nSee [extra](./extra.md).",
            );
            write("skills/alpha/extra.md", "extra body");
            write(
                "skills/beta/SKILL.md",
                "---\nname: beta\ndescription: b\n---\n# Beta body",
            );
            write("skills/shared/RATING.md", "rating doc");
            write("outside.md", "outside the skills folder");
            std::fs::create_dir_all(base.join("empty")).unwrap();
            Self(base)
        }

        /// 技能根目录。
        fn root(&self) -> String {
            self.0
                .join("sec-audit-skills")
                .to_string_lossy()
                .into_owned()
        }

        /// 临时根下某个子路径（`missing` 不存在，`empty` 是空目录）。
        fn sub(&self, name: &str) -> String {
            self.0.join(name).to_string_lossy().into_owned()
        }
    }

    impl Drop for TempBundle {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 技具调用的错误文案（断言用）。
    async fn tool_err(dir: &str, name: &str, args: Value) -> String {
        call_tool_in(dir, name, &args)
            .await
            .unwrap_err()
            .to_string()
    }

    /// 资源读取的错误文案（断言用）。
    async fn resource_err(dir: &str, uri: &str) -> String {
        resources_read_in(dir, uri).await.unwrap_err()
    }

    /// list_skills 列目录（可过滤）；load_skill 读主文件（带附带文件清单）与附带文件；
    /// 参数缺失 / 未命中 / 越界 / 目录不可用都给出可读的错误。
    #[tokio::test]
    async fn tools_list_and_load() {
        let tmp = TempBundle::new();
        let dir = tmp.root();
        let all = call_tool_in(&dir, "list_skills", &json!({})).await.unwrap();
        assert!(all.starts_with("本地技能库共 2 个技能"), "{all}");
        assert!(
            all.contains("- alpha：router skill\n") && all.contains("- beta：b\n"),
            "{all}"
        );

        let hit = call_tool_in(&dir, "list_skills", &json!({ "query": "router" }))
            .await
            .unwrap();
        assert!(
            hit.contains("有 1 个") && !hit.contains("- beta："),
            "{hit}"
        );

        let main = call_tool_in(&dir, "load_skill", &json!({ "name": "alpha" }))
            .await
            .unwrap();
        assert!(
            main.starts_with(
                "技能「alpha」完整内容如下（本地技能 skills/alpha/SKILL.md）：\n# Alpha"
            ),
            "{main}"
        );
        assert!(main.contains("- extra.md"), "{main}");

        let file = call_tool_in(
            &dir,
            "load_skill",
            &json!({ "name": "alpha", "file": "./extra.md" }),
        )
        .await
        .unwrap();
        assert!(file.ends_with("extra body"), "{file}");

        assert!(tool_err(&dir, "load_skill", json!({}))
            .await
            .contains("缺少 name"));
        assert!(tool_err(&dir, "load_skill", json!({ "name": "nope" }))
            .await
            .contains("没有名为「nope」"));
        // 越出技能根目录的路径：沙箱拒绝，原样回给模型。
        assert!(tool_err(
            &dir,
            "load_skill",
            json!({ "name": "alpha", "file": "../../../etc/passwd" })
        )
        .await
        .contains("超出技能目录范围"));
        assert!(tool_err(&dir, "bogus", json!({}))
            .await
            .contains("未知的技能工具"));
        // 目录不可用（不是绝对路径）：失败带说明。
        assert!(call_tool_in("relative/path", "list_skills", &json!({}))
            .await
            .unwrap_err()
            .to_string()
            .contains("绝对路径"));
    }

    /// 资源：清单每个技能一条；读主文件带附带文件的 URI，读附带文件返回原文；
    /// 越界 URI 被沙箱拒绝；目录不可用时清单退化为空而不是报错。
    #[tokio::test]
    async fn resources_list_and_read() {
        let tmp = TempBundle::new();
        let dir = tmp.root();
        let resources = resources_list_in(&dir).await.unwrap();
        let uris: Vec<&str> = resources
            .iter()
            .map(|r| r["uri"].as_str().unwrap())
            .collect();
        assert_eq!(uris, ["xterm://skill/alpha", "xterm://skill/beta"]);

        let main = resources_read_in(&dir, "xterm://skill/alpha")
            .await
            .unwrap();
        let text = main["contents"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("# Alpha"), "{text}");
        assert!(
            text.contains("- extra.md → xterm://skill/alpha/extra.md"),
            "{text}"
        );
        assert_eq!(main["contents"][0]["mimeType"], "text/markdown");

        let file = resources_read_in(&dir, "xterm://skill/alpha/extra.md")
            .await
            .unwrap();
        assert_eq!(file["contents"][0]["text"], "extra body");
        assert_eq!(file["contents"][0]["uri"], "xterm://skill/alpha/extra.md");

        assert!(resource_err(&dir, "https://example.com/x.md")
            .await
            .contains("未知的资源 URI"));
        assert!(resource_err(&dir, "xterm://skill/nope")
            .await
            .contains("没有名为「nope」"));
        assert!(
            resource_err(&dir, "xterm://skill/alpha/../../../etc/passwd")
                .await
                .contains("超出技能目录范围")
        );
        assert!(resources_list_in(&tmp.sub("missing"))
            .await
            .unwrap()
            .is_empty());
    }

    /// 提示词：清单每个技能一条；get 返回一条 user 消息，正文是技能内容。
    #[tokio::test]
    async fn prompts_list_and_get() {
        let tmp = TempBundle::new();
        let dir = tmp.root();
        let prompts = prompts_list_in(&dir).await.unwrap();
        assert_eq!(
            prompts[0],
            json!({ "name": "alpha", "description": "router skill" })
        );
        assert_eq!(prompts[1], json!({ "name": "beta", "description": "b" }));

        let got = prompts_get_in(&dir, "beta").await.unwrap();
        assert_eq!(got["description"], "b");
        assert_eq!(got["messages"][0]["role"], "user");
        assert_eq!(got["messages"][0]["content"]["type"], "text");
        let text = got["messages"][0]["content"]["text"].as_str().unwrap();
        assert!(text.contains("# Beta body"), "{text}");
        // alpha 的提示词同样带附带文件清单。
        let alpha = prompts_get_in(&dir, "alpha").await.unwrap();
        let alpha_text = alpha["messages"][0]["content"]["text"].as_str().unwrap();
        assert!(
            alpha_text.contains("xterm://skill/alpha/extra.md"),
            "{alpha_text}"
        );

        assert!(prompts_get_in(&dir, "nope")
            .await
            .unwrap_err()
            .contains("没有名为「nope」"));
        assert!(prompts_get_in(&dir, " ")
            .await
            .unwrap_err()
            .contains("缺少 name"));
        assert!(prompts_list_in(&tmp.sub("missing"))
            .await
            .unwrap()
            .is_empty());
    }

    /// initialize 的 instructions：有技能时给出数量与用法；技能库为空 / 目录不可用时不给。
    #[tokio::test]
    async fn instructions_reflect_catalog() {
        let tmp = TempBundle::new();
        let text = instructions_in(&tmp.root()).await.unwrap();
        assert!(
            text.starts_with("本地技能：X-Term 在本服务上提供了 2 个本地技能"),
            "{text}"
        );
        assert!(text.contains("list_skills") && text.contains("load_skill"));
        assert!(instructions_in(&tmp.sub("empty")).await.is_none());
        assert!(instructions_in(&tmp.sub("missing")).await.is_none());
    }
}
