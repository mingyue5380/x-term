//! AI 工具调用（Tool Calling）能力。
//!
//! 本模块定义了 X-Term 向 LLM 暴露的工具集合，以及工具执行器与安全护栏。
//!
//! # 概念
//!
//! - [`ToolDef`]：工具定义，发给模型的 JSON Schema 描述。
//! - [`ToolCall`]：模型返回的工具调用请求（id + name + 已解析的参数）。
//! - [`ToolResult`]：工具执行结果，回填给模型。
//! - [`ToolApproval`]：用户对工具调用的确认/拒绝（前端通过命令发回）。
//!
//! # 工具集
//!
//! - `exec_ssh`：在指定 SSH 会话对应的服务器上执行命令（非交互 `channel.exec`）。
//! - `terminal_snapshot`：取指定终端最近输出。
//! - `exec_sql`：在指定 MySQL 连接上执行 SQL。
//! - `list_db_tables`：列出当前数据库的表。
//! - `describe_table`：描述表结构。
//! - `read_file` / `write_file` / `list_files`：本地文件读写（设置页开启"本地文件
//!   读写"后才下发）。只能在各助手工作目录（沙箱）内操作，详见 [`file_tools`]。
//! - `desktop_screenshot` / `desktop_click` / `desktop_type` / `desktop_key`：操作
//!   内嵌 RDP 远程桌面（多模态模型 + 活动 RDP 会话时启用）。执行体在**前端**
//!   （IronRDP WASM 会话），后端只负责下发与等待回执，详见 [`desktop_tools`]。
//! - `todo_write`：任务清单记账工具（agent 模式**始终**下发，不受上下文裁剪）。
//!   整表替换语义，emit `ai:todo` 事件供前端渲染，详见 [`todo_tool`]。
//! - `load_skill`：加载一条技能的完整内容——对话总结技能按标题精确匹配，本地
//!   技能目录（Agent Skills 格式）里的技能按名称加载、附带文件按相对路径加载。
//!   该域存在可用技能时下发，详见 [`skill_tool`]。
//!
//! # 执行流程
//!
//! 1. 调用方（`commands::ai::run_agent_loop`）把 [`all_tools`] 发给模型。
//! 2. 模型返回 `Vec<ToolCall>`，调用方依次：
//!    - emit `ai:tool_call` 事件（含 [`is_dangerous`] 标记与 [`describe_call`] 描述）；
//!    - 通过 `oneshot` 阻塞等待前端确认；
//!    - 调用 [`execute_tool`] 执行，emit `ai:tool_result`；
//!    - 把结果以 role="tool" 消息回填给模型。
//!
//! # 安全
//!
//! [`is_dangerous`] 是一道静态护栏，对若干"灾难性"模式（rm -rf /、mkfs、fork bomb、
//! DROP/TRUNCATE、无 WHERE 的 DELETE 等）返回 true，前端据此红色高亮 + 二次确认。
//! 这并非沙箱：执行端不做拦截，仍按用户最终决定执行。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::AppHandle;
use tokio::time::timeout;

use crate::ai::local_skills;
use crate::ai::provider::ImagePart;
use crate::database::script_split::{next_span, ScanOpts, Span};
use crate::error::{AppError, AppResult};
use crate::state::AppState;
use crate::utils::{format_query_result, strip_ansi};

// ===========================================================================
// 类型定义
// ===========================================================================

/// 一个工具的定义（发给模型的 JSON Schema 描述）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema 描述参数。
    pub parameters: Value,
}

/// 模型返回的工具调用请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// 参数（已解析的 JSON 对象）。
    pub arguments: Value,
}

/// 工具执行结果（回填给模型）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    pub ok: bool,
    pub output: String,
}

impl ToolResult {
    pub fn ok<S: Into<String>>(output: S) -> Self {
        Self {
            ok: true,
            output: output.into(),
        }
    }

    pub fn err<S: Into<String>>(output: S) -> Self {
        Self {
            ok: false,
            output: output.into(),
        }
    }
}

/// 用户对工具调用的确认/拒绝（前端通过命令发回）。
pub struct ToolApproval {
    pub approved: bool,
}

/// 桌面工具（desktop_*）的前端执行回执（通过 `ai_desktop_tool_respond` 命令发回）。
///
/// RDP 会话（IronRDP WASM）活在前端，桌面工具的后端侧无法执行——编排层 emit
/// `ai:tool_call` 后阻塞在 [`crate::state::AppState::pending_desktop_calls`]，
/// 等待前端「批准 + 执行」一体回执：
/// - `approved=false`：用户拒绝（或请求被终止）；
/// - `approved=true`：`ok` / `output` 为执行结果；`image` 仅 `desktop_screenshot`
///   附带（mime + base64），编排层把它作为图片消息回填给模型（role=tool 消息
///   不允许携带图片，需追加一条带图的 user 消息）。
pub struct DesktopToolOutcome {
    pub approved: bool,
    pub ok: bool,
    pub output: String,
    pub image: Option<ImagePart>,
}

/// 模型提问的单个问题（`ask_user_question` 参数项）。
///
/// `id` 必须稳定唯一（前端回传答案时原样带回）；`options` 提供可选项，
/// `multi_select` 允许勾选多个（缺省单选）。与 dsh `tool-ask-user` 的
/// question 结构一致。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUserQuestion {
    pub id: String,
    pub question: String,
    #[serde(default)]
    pub header: Option<String>,
    #[serde(default)]
    pub options: Vec<AskUserOption>,
    #[serde(default)]
    pub multi_select: bool,
}

/// `AskUserQuestion` 的可选项。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUserOption {
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// 用户对某个问题的回答（前端 `ai_ask_user_respond` 发回）。
///
/// `selected` 为勾选的选项 label；`custom` 为自由输入——单选时覆盖 `selected`，
/// 多选时与 `selected` 并存。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUserAnswer {
    pub id: String,
    #[serde(default)]
    pub selected: Vec<String>,
    #[serde(default)]
    pub custom: Option<String>,
}

/// `ask_user_question` 工具的前端回答回执。
///
/// 执行体在**前端**（用户填写回答）——编排层 emit `ai:tool_call` 后阻塞在
/// [`crate::state::AppState::pending_ask_user_calls`]，等待前端通过
/// `ai_ask_user_respond` 命令回传答案：
/// - `answered=false`：用户取消 / 请求被终止 / 确认超时；
/// - `answered=true`：`answers` 为逐题回答（按 `id` 与问题对应）。
pub struct AskUserOutcome {
    pub answered: bool,
    pub answers: Vec<AskUserAnswer>,
}

// ===========================================================================
// 常量
// ===========================================================================

/// 单命令执行超时（30 秒）。
const EXEC_TIMEOUT: Duration = Duration::from_secs(30);
/// SQL 执行超时（120 秒）。
///
/// AI 的 SQL 工具（exec_sql / list_db_tables / describe_table）在并发段执行
/// 并持有全局并发许可：没有超时时一条挂死语句（`SELECT SLEEP(3600)`、锁等待、
/// 大表扫描）会把整个会话卡到用户手动"终止"，白名单模式下还可能是提示注入
/// 诱导发起的。
const SQL_EXEC_TIMEOUT: Duration = Duration::from_secs(120);
/// `exec_ssh` 回填给调用方的输出上限（16 KiB，按字节计，在字符边界上截断）。
///
/// AI 工具（独立连接 / 终端可视化）与 MCP 服务端（exec、堡垒机）共用这一处，
/// 相关的截断与收集函数见 [`truncate_output`]、[`truncate_output_for_mcp`]、
/// [`collect_exec_output`]。
pub const EXEC_OUTPUT_CAP: usize = 16 * 1024;
/// exec_ssh（终端可视化模式）返回给 AI 的输出截断上限，与 [`EXEC_OUTPUT_CAP`] 同值：
/// 两种执行模式对回填给模型的输出大小限制相同。
const MAX_EXEC_OUTPUT_BYTES: usize = EXEC_OUTPUT_CAP;
/// terminal_snapshot 默认返回字节数（16 KiB）。
const SNAPSHOT_DEFAULT_BYTES: usize = 16 * 1024;
/// terminal_snapshot 允许的最大字节数（与终端输出环形缓冲容量一致）。
///
/// 之前上限被死死卡在默认值（8 KiB），模型想取更多也拿不到；现在允许申请
/// 到环形缓冲全量，作为 exec_ssh 可视化模式截断/失败后的兜底路径。
const SNAPSHOT_MAX_BYTES: usize = crate::ssh::session::OUTPUT_BUFFER_CAP;
/// read_file 单文件读取上限（1 MiB）。超出拒绝，防上下文爆炸。
const MAX_FILE_READ_BYTES: usize = 1024 * 1024;
/// write_file 单次写入上限（10 MiB）。
const MAX_FILE_WRITE_BYTES: usize = 10 * 1024 * 1024;
/// list_files 单目录最多返回条目数。
const MAX_LIST_ENTRIES: usize = 200;
/// load_skill 单条对话总结技能内容返回上限（4 KiB）。技能内容由对话总结生成
/// （≤500 字），该上限仅作防御（防用户手动编辑出超长内容撑爆上下文）。
/// 本地技能文件的上限另见 [`local_skills::MAX_FILE_BYTES`]。
const MAX_SKILL_BYTES: usize = 4 * 1024;

// ===========================================================================
// 工具集
// ===========================================================================

/// 返回全部工具定义。
///
/// 工具参数用 `serde_json::json!` 构造 JSON Schema；厂商实现按 OpenAI 兼容
/// 协议封装（包成 `function.parameters`）。
/// SSH 上下文工具集（有活动终端时启用）。
///
/// - `exec_ssh`：在服务器执行 shell 命令。
/// - `terminal_snapshot`：读取终端最近输出。
pub fn ssh_tools() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "exec_ssh".into(),
            description: "在指定的 SSH 终端会话对应的服务器上执行一条 shell 命令，\
返回标准输出和标准错误的合并文本。适用于查询系统状态（如 ps、df、netstat、\
cat 配置文件等）。单命令超时 30 秒，输出截断 16KB（超出会附截断提示；\
如需更完整内容可调用 terminal_snapshot）。"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "sessionId": {
                        "type": "string",
                        "description": "目标 SSH 终端会话的实例 id。必须使用系统提示「当前可用上下文」中给出的 sessionId；不要复用对话历史里旧轮次的 id（用户可能已切换终端）"
                    },
                    "command": {
                        "type": "string",
                        "description": "要执行的 shell 命令（单条，非交互）"
                    }
                },
                "required": ["sessionId", "command"]
            }),
        },
        ToolDef {
            name: "terminal_snapshot".into(),
            description: "获取指定 SSH 终端会话最近的屏幕输出（默认 16KB，\
可通过 maxBytes 申请最多 256KB），用于了解用户当前看到了什么、上下文是什么。\
命令输出被截断或缺失时，用它获取终端最近输出。"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "sessionId": {
                        "type": "string",
                        "description": "目标 SSH 终端会话的实例 id。必须使用系统提示「当前可用上下文」中给出的 sessionId；不要复用对话历史里旧轮次的 id（用户可能已切换终端）"
                    },
                    "maxBytes": {
                        "type": "integer",
                        "description": "最多返回的字节数，可省略（默认 16384，即 16KB）",
                        "minimum": 1,
                        "maximum": 262144
                    }
                },
                "required": ["sessionId"]
            }),
        },
    ]
}

/// MySQL 上下文工具集（有活动数据库连接时启用）。
///
/// - `exec_sql`：执行 SQL（能否写由 SQL 执行模式决定，是否确认由运行模式决定）。
/// - `list_db_tables`：列出当前库的表。
/// - `describe_table`：查看表结构。
pub fn sql_tools() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "exec_sql".into(),
            description: "在指定的数据库连接上执行 SQL（支持 MySQL 与 PostgreSQL，\
按用户当前打开的连接方言书写 SQL）。默认只读（SELECT/SHOW/EXPLAIN/DESCRIBE）；\
写操作（INSERT/UPDATE/DELETE/DDL）能否执行取决于用户的 SQL 执行模式，是否需要用户批准取决于运行模式。返回列名和行（最多 100 行）。".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "dbConnId": {
                        "type": "string",
                        "description": "数据库连接 id。必须使用系统提示「当前可用上下文」中给出的 dbConnId；不要复用对话历史里旧轮次的 id（用户可能已切换连接）"
                    },
                    "sql": { "type": "string" },
                    "limit": {
                        "type": "integer",
                        "description": "返回行数上限，默认 100（最大 1000，超出按 1000 处理）",
                        "minimum": 1,
                        "maximum": 1000
                    }
                },
                "required": ["dbConnId", "sql"]
            }),
        },
        ToolDef {
            name: "list_db_tables".into(),
            description: "列出指定数据库连接当前库的所有表名（PostgreSQL 表名带 \
schema 前缀，如 public.users）。".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "dbConnId": {
                        "type": "string",
                        "description": "数据库连接 id。必须使用系统提示「当前可用上下文」中给出的 dbConnId；不要复用对话历史里旧轮次的 id（用户可能已切换连接）"
                    }
                },
                "required": ["dbConnId"]
            }),
        },
        ToolDef {
            name: "describe_table".into(),
            description: "返回指定表的列结构（字段名、类型、是否可空、默认值）。\
table 可用限定名（MySQL 为 `database.table`，PostgreSQL 为 `schema.table`，推荐，\
尤其当连接未指定默认库时），或仅 `table`（取当前默认库）。".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "dbConnId": {
                        "type": "string",
                        "description": "数据库连接 id。必须使用系统提示「当前可用上下文」中给出的 dbConnId；不要复用对话历史里旧轮次的 id（用户可能已切换连接）"
                    },
                    "table": {
                        "type": "string",
                        "description": "表名，可用 `database.table` 限定（如 apidoc.api_keys）或仅 table"
                    }
                },
                "required": ["dbConnId", "table"]
            }),
        },
    ]
}

/// RDP 桌面上下文工具集（有活动内嵌 RDP 会话且激活模型为多模态时启用）。
///
/// - `desktop_screenshot`：截取当前 RDP 桌面整屏画面（PNG），作为**图片**回传给
///   模型（多模态视觉）。坐标与截图共用同一像素坐标系。
/// - `desktop_click`：在截图坐标系的 (x, y) 像素位置点击（左/右/中键，可双击）。
/// - `desktop_type`：把文本输入到远端当前焦点处（Unicode 通道，不支持组合键）。
/// - `desktop_key`：按下一个键（DOM `KeyboardEvent.code`），可带修饰键组合。
///
/// 与 exec_ssh 等后端工具不同：这些工具的执行体在**前端**（IronRDP WASM 会话），
/// 后端只负责 emit `ai:tool_call` 并等待前端通过 `ai_desktop_tool_respond` 回传
/// 结果（见 [`crate::commands::ai::run_agent_loop`]），因此 `execute_tool` 不会
/// 分派到它们。
pub fn desktop_tools() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "desktop_screenshot".into(),
            description: "截取当前活动 RDP 远程桌面的整屏画面（PNG 图片，会直接展示给你）。\
坐标与截图使用同一像素坐标系。执行任何点击/输入前都应先截图了解当前界面，\
操作完成后再截图确认结果。"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        },
        ToolDef {
            name: "desktop_click".into(),
            description: "在远端桌面截图的像素坐标系中，点击 (x, y) 位置。\
button 可选 left（默认）/right/middle；double=true 时双击。\
点击前先 desktop_screenshot 确认坐标，点击后用 desktop_screenshot 确认效果。"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "x": {
                        "type": "integer",
                        "description": "截图坐标系中的横坐标（像素，从 0 开始）"
                    },
                    "y": {
                        "type": "integer",
                        "description": "截图坐标系中的纵坐标（像素，从 0 开始）"
                    },
                    "button": {
                        "type": "string",
                        "enum": ["left", "right", "middle"],
                        "description": "鼠标按键，默认 left"
                    },
                    "double": {
                        "type": "boolean",
                        "description": "是否双击，默认 false"
                    }
                },
                "required": ["x", "y"]
            }),
        },
        ToolDef {
            name: "desktop_type".into(),
            description: "把文本输入到远端桌面当前焦点位置（如输入框、编辑器、终端），\
通过 Unicode 输入通道发送，等价于用户在远端键入。不支持快捷键/组合键（如 Ctrl+C），\
组合键请用 desktop_key。输入前请确认焦点在目标输入框上。"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "要输入的完整文本（单次调用上限 2000 字符）"
                    }
                },
                "required": ["text"]
            }),
        },
        ToolDef {
            name: "desktop_key".into(),
            description: "向远端桌面发送一次按键。code 使用 DOM KeyboardEvent.code 值\
（如 \"Enter\"、\"Escape\"、\"Tab\"、\"Backspace\"、\"F5\"、\"KeyA\"、\"ArrowDown\"）；\
modifiers 为可选修饰键 code 列表（如 [\"ControlLeft\",\"ShiftLeft\",\"AltLeft\"]），\
按下主键后按相反顺序释放。适合快捷键组合、回车确认、方向键等 desktop_type 覆盖不了的输入。"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "主键的 KeyboardEvent.code（如 Enter / Escape / F5 / KeyA）"
                    },
                    "modifiers": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "可选修饰键 code 列表，如 [\"ControlLeft\"]"
                    }
                },
                "required": ["code"]
            }),
        },
    ]
}


/// 本地文件读写工具集（设置页开启"本地文件读写"后才由编排层下发）。
///
/// 两个助手域（终端助手 / 数据库助手）共用同一组工具定义；执行时按请求所属的
/// domain（"ssh" / "db"）取该域在设置里配置的工作目录，路径参数一律视为
/// **相对工作目录的路径**（如 `data/users.csv`），绝对路径与 `..` 逃逸被拒绝。
///
/// - `read_file`：读取工作目录内文本文件（≤1 MiB，二进制拒绝）。
/// - `write_file`：写入文本到工作目录内文件（覆盖已有文件标记危险，需人工确认）。
/// - `list_files`：列出工作目录/子目录内容（帮助 AI 了解有哪些文件可用）。
pub fn file_tools() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "read_file".into(),
            description: "读取本地工作目录内的文本文件内容，返回原始文本。\
path 是相对工作目录的路径（如 data/users.csv），不允许绝对路径或 .. 逃逸。\
单文件上限 1MB；二进制文件会被拒绝。"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "相对工作目录的文件路径，如 data/users.csv"
                    }
                },
                "required": ["path"]
            }),
        },
        ToolDef {
            name: "write_file".into(),
            description: "把文本内容写入本地工作目录内的文件。path 是相对工作目录的路径，\
不允许绝对路径或 .. 逃逸。父目录需已存在（不会自动创建多级目录）。\
若目标文件已存在会被覆盖（用户会收到危险确认）。适合导出数据、保存脚本等。"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "相对工作目录的文件路径，如 out/users.csv"
                    },
                    "content": {
                        "type": "string",
                        "description": "要写入的完整文本内容"
                    }
                },
                "required": ["path", "content"]
            }),
        },
        ToolDef {
            name: "list_files".into(),
            description: "列出工作目录（或相对其的子目录）内的条目：文件名、类型（文件/目录）、\
大小。path 省略时列工作目录根。用于了解有哪些文件可用、确认输出文件是否已存在。"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "相对工作目录的目录路径，省略或空串表示工作目录本身"
                    }
                },
                "required": []
            }),
        },
    ]
}

/// 任务清单工具（借鉴 deepseek-harness `tool-todo`）。
///
/// `todo_write(todos: [{content, status}])`：模型**整表替换**当前任务清单，
/// 无部分更新/单条编辑——每次调用都携带完整清单，前端按事件流 last-write-wins
/// 展示。status 取值 `pending`（待办）/ `in_progress`（进行中）/ `completed`（已完成）。
///
/// 该工具是纯记账（无副作用、不需要确认），agent 模式下**始终下发**，不受
/// 活动上下文裁剪影响。清单状态不落后端（前端按会话持有），执行器只负责
/// 校验与 emit `ai:todo` 事件。
pub fn todo_tool() -> ToolDef {
    ToolDef {
        name: "todo_write".into(),
        description: "维护当前任务的任务清单（**整表替换**：每次调用都必须携带当前完整的\
任务清单，而不是只写变化的部分）。适用于多步骤任务：任务开始前列出所有步骤，\
每完成/进行到一步就调用一次更新对应项状态。\
status 取值：pending（待办）、in_progress（进行中）、completed（已完成）。\
任务全部完成或放弃时调用一次，把清单改为空数组 []。"
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "description": "当前完整任务清单（全部步骤）",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": {
                                "type": "string",
                                "description": "任务步骤描述（非空、不重复）"
                            },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "completed"],
                                "description": "该步骤当前状态"
                            }
                        },
                        "required": ["content", "status"]
                    }
                }
            },
            "required": ["todos"]
        }),
    }
}

/// 技能加载工具（借鉴 deepseek-harness `tool-skill`）。
///
/// agent 模式下系统提示词只注入**技能目录摘要**，模型需要完整技能内容时调用本
/// 工具按需加载。是只读操作，自动放行。仅当该助手域存在已启用的对话总结技能、
/// 或配置了本地技能目录时由编排层下发。
///
/// 两个来源：
/// - 对话总结技能：按**标题精确匹配**；
/// - 本地技能目录（Agent Skills 格式）：按**技能名**加载 `SKILL.md`，`file` 参数
///   取技能的附带文件（路径相对技能目录），见 [`local_skills`]。
pub fn skill_tool() -> ToolDef {
    ToolDef {
        name: "load_skill".into(),
        description: "加载一条技能的完整内容。name 必须与系统提示词技能目录中的\
名称**完全一致**（对话总结技能用标题，本地技能用技能名）。仅当你需要该技能的\
完整步骤/命令细节时调用；目录摘要已足够理解任务时不必加载。加载后按技能内容\
执行，不要重复加载同一技能。本地技能正文引用的附带文件用 file 参数加载。"
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "技能名称（与技能目录中的名称完全一致）"
                },
                "file": {
                    "type": "string",
                    "description": "可选，仅本地技能：技能附带文件的路径，相对该技能的目录，\
如 RED_TEAM.md、references/x.md。技能正文里以 ./ 或 ../ 开头的相对路径按原样传入\
（如 ../shared/SEVERITY_RATING.md、../别的技能/SKILL.md）。省略时加载技能主文件 SKILL.md"
                }
            },
            "required": ["name"]
        }),
    }
}

/// 返回全部工具定义（SSH + SQL）。保留用于测试/兼容；运行时按上下文裁剪请用
/// [`tools_for_context`]。
pub fn all_tools() -> Vec<ToolDef> {
    let mut v = ssh_tools();
    v.extend(sql_tools());
    v
}

/// 向用户提问工具（借鉴 deepseek-harness `tool-ask-user`）。
///
/// 模型在信息不足（端口/目录/方案取舍/需要用户确认）时调用，由前端渲染为
/// 问题表单（选项 + 自由输入），用户的回答作为 tool 结果回填上下文——避免
/// 模型瞎猜或空转。执行体在**前端**（类似桌面工具）：编排层 emit
/// `ai:tool_call` 后等待 `ai_ask_user_respond` 回执。agent 模式无条件下发。
pub fn ask_user_tool() -> ToolDef {
    ToolDef {
        name: "ask_user_question".into(),
        description: "向用户提出一个或多个问题，获取继续执行所需的信息（端口、\
路径、目标主机、方案取舍、确认等）。适用于信息不足或需要用户决策时：\
不要猜测关键信息，直接提问。每个问题需提供稳定的 id、问题文本，可附选项\
（label + 可选说明；推荐项放第一位并在 label 末尾加 (Recommended)）与多选\
开关。一次最多提问 4 个问题。答案会在你的下一轮上下文中以 \
{\"answers\":[{\"id\",\"selected\",\"custom\"}]} 形式返回。"
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "description": "要问的问题列表（1-4 个）",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {
                                "type": "string",
                                "description": "稳定且唯一的问题 id（回传答案时原样带回）"
                            },
                            "question": {
                                "type": "string",
                                "description": "问题文本（简明、具体）"
                            },
                            "header": {
                                "type": "string",
                                "description": "可选短标题（≤12 字符）"
                            },
                            "options": {
                                "type": "array",
                                "description": "可选项（缺省为自由输入）",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": { "type": "string", "description": "选项文本" },
                                        "description": { "type": "string", "description": "选项说明（可选）" }
                                    },
                                    "required": ["label"]
                                }
                            },
                            "multi_select": {
                                "type": "boolean",
                                "description": "是否允许多选（缺省单选）"
                            }
                        },
                        "required": ["id", "question"]
                    }
                }
            },
            "required": ["questions"]
        }),
    }
}

/// 校验 ask_user_question 参数（纯函数，便于单元测试）。
///
/// 规则：questions 必须是 1-4 个问题；每题 id / question 非空；options 每项
/// label 非空。返回 Err(可读错误信息)。
pub fn validate_ask_user_questions(args: &Value) -> Result<Vec<AskUserQuestion>, String> {
    let Some(list) = args.get("questions").and_then(Value::as_array) else {
        return Err("ask_user_question 缺少 questions 参数（必须是数组）".into());
    };
    if list.is_empty() {
        return Err("questions 不能为空".into());
    }
    if list.len() > 4 {
        return Err("一次最多提问 4 个问题".into());
    }
    let mut questions: Vec<AskUserQuestion> = Vec::with_capacity(list.len());
    let mut seen: HashSet<String> = HashSet::new();
    for (i, q) in list.iter().enumerate() {
        let id = match q.get("id").and_then(Value::as_str) {
            Some(s) => s.trim().to_string(),
            None => return Err(format!("第 {} 个问题缺少 id", i + 1)),
        };
        if id.is_empty() {
            return Err(format!("第 {} 个问题的 id 为空", i + 1));
        }
        if !seen.insert(id.clone()) {
            return Err(format!("问题 id 重复：{id}"));
        }
        let question = match q.get("question").and_then(Value::as_str) {
            Some(s) => s.trim().to_string(),
            None => return Err(format!("第 {} 个问题缺少 question 文本", i + 1)),
        };
        if question.is_empty() {
            return Err(format!("第 {} 个问题的 question 为空", i + 1));
        }
        let header = q
            .get("header")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let multi_select = q.get("multi_select").and_then(Value::as_bool).unwrap_or(false);
        let mut options: Vec<AskUserOption> = Vec::new();
        if let Some(opts) = q.get("options").and_then(Value::as_array) {
            // 前端表单以 label 作为勾选 key，重复 label 会互相覆盖 → 必须唯一。
            let mut opt_seen: HashSet<String> = HashSet::new();
            for (j, o) in opts.iter().enumerate() {
                let label = match o.get("label").and_then(Value::as_str) {
                    Some(s) => s.trim().to_string(),
                    None => return Err(format!("第 {} 个问题第 {} 个选项缺少 label", i + 1, j + 1)),
                };
                if label.is_empty() {
                    return Err(format!("第 {} 个问题第 {} 个选项的 label 为空", i + 1, j + 1));
                }
                if !opt_seen.insert(label.clone()) {
                    return Err(format!("第 {} 个问题的选项 label 重复：{label}", i + 1));
                }
                options.push(AskUserOption {
                    label,
                    description: o
                        .get("description")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty()),
                });
            }
        }
        questions.push(AskUserQuestion {
            id,
            question,
            header,
            options,
            multi_select,
        });
    }
    Ok(questions)
}

/// 把用户回答格式化为回填给模型的 tool 结果文本（dsh 规范：
/// `{"answers":[{id, selected, custom}]}`，compact JSON 单行）。
pub fn format_ask_user_answers(answers: &[AskUserAnswer]) -> String {
    serde_json::json!({ "answers": answers }).to_string()
}

/// 按当前活动上下文裁剪工具集（块A 核心逻辑）。
///
/// - 提供活动终端 → 启用 SSH 工具；
/// - 提供活动 MySQL 连接 → 启用 SQL 工具；
/// - 提供活动内嵌 RDP 会话 → 启用桌面工具（调用方还需保证激活模型为多模态，
///   否则模型看不懂截图——见 [`crate::commands::ai::ai_chat`] 的门控）；
/// - 皆无 → 返回空（agent 模式下模型只能纯文本对话，前端系统提示会告知
///   "未检测到可用上下文"）。
///
/// `active_terminal_id` / `active_db_conn_id` / `active_desktop_id` 只要**非空字符串**
/// 即视为有该上下文（具体值是否有效由执行期自然校验——SSH/SQL 工具找不到对应实例
/// 会返回错误；桌面工具由前端执行，找不到 RDP 控制句柄同样回填错误）。
pub fn tools_for_context(
    active_terminal_id: Option<&str>,
    active_db_conn_id: Option<&str>,
    active_desktop_id: Option<&str>,
) -> Vec<ToolDef> {
    let mut tools: Vec<ToolDef> = Vec::new();
    if active_terminal_id.map(|s| !s.is_empty()).unwrap_or(false) {
        tools.extend(ssh_tools());
    }
    if active_db_conn_id.map(|s| !s.is_empty()).unwrap_or(false) {
        tools.extend(sql_tools());
    }
    if active_desktop_id.map(|s| !s.is_empty()).unwrap_or(false) {
        tools.extend(desktop_tools());
    }
    tools
}

/// 判断一个工具是否为桌面工具（RDP 控制，执行体在前端）。
///
/// 编排层据此把执行路径从「后端 `execute_tool`」切换到「emit + 等待前端回执」。
pub fn is_desktop_tool(name: &str) -> bool {
    matches!(
        name,
        "desktop_screenshot" | "desktop_click" | "desktop_type" | "desktop_key"
    )
}

/// 从一组工具定义中提取名称集合，用于执行期校验模型是否幻觉调用了未 advertised 的工具。
pub fn allowed_tool_names(tools: &[ToolDef]) -> HashSet<String> {
    tools.iter().map(|t| t.name.clone()).collect()
}

// ===========================================================================
// 会话路由纠偏（跟随模式核心护栏）
// ===========================================================================

/// 按工具名取需要纠偏的（参数名, 活动 id）。
fn reroute_target<'a>(
    name: &str,
    active_terminal_id: &'a str,
    active_db_conn_id: &'a str,
) -> Option<(&'static str, &'a str)> {
    match name {
        "exec_ssh" | "terminal_snapshot" => Some(("sessionId", active_terminal_id)),
        "exec_sql" | "list_db_tables" | "describe_table" => Some(("dbConnId", active_db_conn_id)),
        _ => None,
    }
}

/// 把工具调用里的会话 id 强制改写为**请求发起时**的活动上下文 id。
///
/// 痛点：跟随模式下用户切换终端（或数据库）tab 后继续对话，system prompt 虽注入了
/// 新 sessionId，但**对话历史里旧轮次的工具调用仍带着旧 id**——模型经常直接复制
/// 历史参数，命令落到旧终端（用户感知"AI 在旧终端执行"）。提示注入无法保证参数
/// 正确，必须在执行端强制路由（桌面工具早有同等防护：desktop_id 快照透传前端）。
///
/// 规则（`active_*` 为空 = 该域无活动上下文，工具本就未 advertised，不动参数）：
/// - 参数缺失 → 自动补全为活动 id；
/// - 参数与活动 id 不一致（多为历史里的旧 id 或幻觉值）→ 改写为活动 id。
///
/// 返回 `(改写后的调用克隆, 提示语)`；无需改写返回 `(None, 空串)`。提示语会由
/// [`execute_tool`] 前置到工具结果，让模型在本轮后续调用中自觉使用正确 id。
fn reroute_session_ids(
    call: &ToolCall,
    active_terminal_id: &str,
    active_db_conn_id: &str,
) -> (Option<ToolCall>, String) {
    let Some((key, active)) = reroute_target(&call.name, active_terminal_id, active_db_conn_id) else {
        return (None, String::new());
    };
    if active.is_empty() {
        return (None, String::new());
    }
    let supplied = call
        .arguments
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("");
    if supplied == active {
        return (None, String::new());
    }
    let mut arguments = if call.arguments.is_object() {
        call.arguments.clone()
    } else {
        json!({})
    };
    arguments[key] = Value::String(active.to_string());
    let id_label = if key == "sessionId" { "sessionId" } else { "dbConnId" };
    let notice = if supplied.is_empty() {
        format!("系统已自动填入当前活动会话的 {id_label}=\"{active}\"，后续调用请直接使用它。")
    } else {
        format!(
            "你传入的 {id_label}=\"{supplied}\" 不是本次请求的活动会话（可能复制了历史消息中的旧 id，\
该会话已不是当前操作对象）。系统已强制改写为当前活动会话 {id_label}=\"{active}\"，\
本次结果来自改写后的会话；后续调用请直接使用 \"{active}\"。"
        )
    };
    (
        Some(ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments,
        }),
        notice,
    )
}

// ===========================================================================
// 工具执行器
// ===========================================================================

/// 工具执行器入口。按 `call.name` 分派到具体实现。
///
/// `allowed` 是本轮 agent loop 实际下发给模型的工具名集合（上下文裁剪后）。
/// 若 `call.name` 不在其中，说明模型幻觉调用了未 advertised 的工具，直接拒绝——
/// 防止"只给了 SSH 工具，模型却调 exec_sql"这类越权。
///
/// `file_domain` 是请求所属助手域（"ssh"/"db"/""），文件工具据此取对应工作目录，
/// `load_skill` 据此过滤技能所属域；非文件工具忽略该参数。
///
/// `request_id` 是当前请求 id：`todo_write` 的 `ai:todo` 事件据此路由到前端会话。
///
/// `active_terminal_id` / `active_db_conn_id` 是请求发起时的活动终端/数据库连接 id
/// （空串 = 无）：执行前先把模型传的 sessionId/dbConnId 纠偏到它们（见
/// [`reroute_session_ids`]），保证命令落在用户当前跟随的目标上，而不是模型从
/// 对话历史里复制的旧会话。
///
/// 任何执行错误都被吞掉并返回 `ToolResult { ok: false, output: <错误信息> }`，
/// 由调用方把错误回填给模型，让模型据此重试或解释给用户。
pub async fn execute_tool(
    app: &AppHandle,
    state: &AppState,
    call: &ToolCall,
    allowed: &HashSet<String>,
    visualization: bool,
    file_domain: &str,
    request_id: &str,
    active_terminal_id: &str,
    active_db_conn_id: &str,
) -> ToolResult {
    if !allowed.contains(&call.name) {
        return ToolResult::err(format!(
            "工具 `{}` 在当前上下文不可用（未提供活动终端或数据库连接）",
            call.name
        ));
    }
    // 会话路由纠偏：模型复制历史旧 id / 漏传参数时，强制改写为请求发起时的
    // 活动上下文 id（跟随模式切 tab 后旧 id 仍留在对话历史里，模型极易照抄）。
    let (rerouted, notice) = reroute_session_ids(call, active_terminal_id, active_db_conn_id);
    let call = rerouted.as_ref().unwrap_or(call);
    let mut result = match call.name.as_str() {
        "exec_ssh" => exec_ssh(state, &call.arguments, visualization).await,
        "terminal_snapshot" => terminal_snapshot(state, &call.arguments),
        "exec_sql" => exec_sql(app, state, &call.arguments, visualization, request_id).await,
        "list_db_tables" => list_db_tables(state, &call.arguments).await,
        "describe_table" => describe_table(state, &call.arguments).await,
        "read_file" => read_file(state, &call.arguments, file_domain),
        "write_file" => write_file(state, &call.arguments, file_domain),
        "list_files" => list_files(state, &call.arguments, file_domain),
        // todo_write：纯记账工具，校验后 emit ai:todo 事件（前端按事件流展示清单）。
        "todo_write" => execute_todo_write(app, request_id, &call.arguments),
        // load_skill：读取技能全文（对话总结技能来自设置，本地技能来自技能目录；
        // 只读，无副作用）。
        "load_skill" => execute_load_skill(state, &call.arguments, file_domain),
        // 桌面工具的执行体在**前端**（IronRDP WASM 会话）：编排层不应把它们
        // 送到这里，若到达说明路由有误，给出明确错误而不是静默失败。
        name if is_desktop_tool(name) => ToolResult::err(format!(
            "工具 `{name}` 应由前端 RDP 会话执行，后端无法直接执行（执行路由异常）"
        )),
        other => ToolResult::err(format!("未知工具: {other}")),
    };
    if !notice.is_empty() {
        // 纠偏提示前置到结果：无论成败模型都能看到，本轮后续调用即会带正确 id。
        result.output = format!("[会话纠偏] {notice}\n\n{}", result.output);
    }
    result
}

/// exec_ssh：在指定 SSH 会话对应服务器上执行命令。
///
/// **两种执行模式**：
/// - **终端可视化**（`visualization = true`）：把命令写入用户活动终端的 PTY
///   （`SshSession::write`），命令和输出实时显示在用户的 xterm 里。返回"已写入终端"
///   确认；模型若需读取结果可继续调 `terminal_snapshot`。这是最贴近"AI 在终端里操作"
///   的体验。
/// - **独立连接**（`visualization = false`，默认）：不复用终端会话已有的 `Handle`
///   （russh 0.45 的 `Handle` 未实现 `Clone`），而是基于该会话的 `session_config_id`
///   新建一条独立 SSH 连接，用 `channel.exec` 执行命令，读完输出后断开。输出干净
///   （无 PTY 转义污染）、隔离性好、规避所有权问题，但用户在终端里看不到。
async fn exec_ssh(state: &AppState, args: &Value, visualization: bool) -> ToolResult {
    // 1. 解析参数。
    let (session_id, command) = match (
        args.get("sessionId").and_then(Value::as_str),
        args.get("command").and_then(Value::as_str),
    ) {
        (Some(s), Some(c)) => (s.to_string(), c.to_string()),
        _ => return ToolResult::err("exec_ssh 缺少 sessionId 或 command 参数"),
    };

    if command.trim().is_empty() {
        return ToolResult::err("command 不能为空");
    }

    log::info!(
        "[agent] exec_ssh 开始：会话 {session_id}，模式 {}，命令：{}",
        if visualization {
            "可视化(写PTY)"
        } else {
            "独立连接"
        },
        truncate_log(&command, 200)
    );

    // 1.5 会话类型：可视化分支与独立连接分支都要用，提前取。
    //
    //    只有 SSH 会话能走独立连接：本地 shell 的 session_config_id 是空串，
    //    Telnet 会话的配置不是 SSH（拿去握手必然协议不匹配）。必须提前给出
    //    明确错误——否则模型会收到"会话配置  不存在"（id 为空串，无法理解）
    //    之类误导信息并反复重试，直到被重复调用守卫硬拦。
    let (session_kind, session_config_id) = {
        let terminals = state.terminals.lock();
        match terminals.get(&session_id) {
            Some(s) => {
                let kind = match s {
                    crate::state::TerminalSession::Ssh(_) => "ssh",
                    crate::state::TerminalSession::Telnet(_) => "telnet",
                    crate::state::TerminalSession::Local(_) => "local",
                };
                (Some(kind), s.session_config_id().to_string())
            }
            None => (None, String::new()),
        }
    };
    let session_kind = match session_kind {
        Some(k) => k,
        None => {
            return ToolResult::err(format!("找不到终端会话 {session_id}"));
        }
    };

    // 1.6 终端可视化模式：把命令写入用户活动终端的 PTY（命令实时显示在 xterm），
    //     并通过"哨兵 echo"检测命令执行完成。
    //
    //     例外：**交互式程序**（top / less / tail -f / vi …）不写进共享终端——
    //     它会接管终端、哨兵永远等不到，30 秒超时后它仍占着终端，下一条命令被
    //     当成它的输入（2026-11-25 审查 B1）。SSH 会话改走下面的独立连接；
    //     本地/Telnet 没有独立连接可用，直接给出可操作的建议。
    if visualization {
        if !is_interactive_command(&command) {
            return exec_ssh_visual(state, &session_id, &command).await;
        }
        if session_kind != "ssh" {
            return ToolResult::err(format!(
                "`{}` 是交互式程序：写进用户终端会接管终端且无法自动收尾，\
                 而本地/Telnet 终端不支持独立连接。请改用非交互形式\
                 （如 `top -b -n1`、`tail -n 200`、`ping -c 4`），或让用户自己在终端里执行",
                command.split_whitespace().next().unwrap_or("该命令")
            ));
        }
        log::info!("[agent] 交互式命令改走独立连接（不写共享终端）: {command}");
    }

    // 2. 独立连接模式只支持 SSH 会话。
    if session_kind != "ssh" {
        let label = if session_kind == "telnet" {
            "Telnet"
        } else {
            "本地 shell"
        };
        return ToolResult::err(format!(
            "exec_ssh 的独立连接模式只支持 SSH 会话（需要会话配置建新连接），\
当前会话 {session_id} 是{label}会话：请直接在用户终端里执行，\
或在设置中开启「终端可视化」让命令写入该终端"
        ));
    }

    // 3. 加载会话配置 + 解析凭据（同步操作；多次获取短生命 DB 连接）。
    let setup: AppResult<(
        crate::storage::sessions_repo::Session,
        crate::ssh::session::ResolvedCredential,
    )> = (|| {
        let session_config = {
            let conn = state.conn()?;
            crate::storage::sessions_repo::get_session(&conn, &session_config_id)?
                .ok_or_else(|| AppError::NotFound(format!("会话配置 {session_config_id} 不存在")))?
        };
        let vault = {
            let guard = state.vault_read()?;
            guard
                .as_ref()
                .ok_or_else(|| AppError::Auth("保险库未解锁".into()))?
                .clone()
        };
        let conn = state.conn()?;
        let resolved = crate::ssh::session::resolve_credential(&session_config, &vault, &conn)?;
        Ok((session_config, resolved))
    })();
    let (session_config, resolved) = match setup {
        Ok(v) => v,
        Err(e) => return ToolResult::err(format!("解析 SSH 凭据失败: {e}")),
    };

    // 4. 新建连接 + exec（整体 30s 超时）。
    let state_clone = state.clone();
    let run = async {
        // 连接（这里复用 SshSession::open 用的 connect_direct）。
        let handle = crate::ssh::client::connect_direct(
            &session_config.host,
            session_config.port,
            &session_config.username,
            &session_config.id,
            resolved.auth_method,
            state_clone,
        )
        .await?;

        // 打开 session channel。
        let mut channel = handle
            .channel_open_session()
            .await
            .map_err(|e| AppError::Ssh(format!("打开 channel 失败: {e}")))?;

        // 请求 exec（want_reply=false）。
        channel
            .exec(false, command.as_str())
            .await
            .map_err(|e| AppError::Ssh(format!("exec 失败: {e}")))?;

        // 循环 channel.wait() 收集 Data / ExtendedData。
        let out = collect_exec_output(&mut channel).await;

        // 断开（忽略错误）。
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "bye", "en")
            .await;

        Ok::<_, AppError>(out)
    };

    match timeout(EXEC_TIMEOUT, run).await {
        Ok(Ok(out)) => ToolResult::ok(render_exec_output(out)),
        Ok(Err(e)) => ToolResult::err(format!("exec_ssh 失败: {e}")),
        Err(_) => ToolResult::err("exec_ssh 执行超时（30s）"),
    }
}

/// 可视化模式执行 SSH 命令：写入活动终端 PTY + 哨兵检测完成 + 按偏移取新增输出。
///
/// 流程：
/// 1. 生成唯一哨兵标记，把命令包装为 `<cmd>; echo <SENTINEL>` 写入 PTY
///    （终端里用户能看到 AI 实际敲的命令和输出）；写入前在同一把锁内记录
///    累计输出字节数作为基准。
/// 2. 轮询终端输出环形缓冲（**全量**，非限长窗口），直到命令执行完毕：
///    - 哨兵出现 ≥2 次（命令回显行 + echo 实际输出行）即完成——常规 shell；
///    - 仅出现 1 次（无回显 shell / 长命令折行拆断回显行内的哨兵 / 回显行
///      已滚出环形缓冲）时，以"缓冲停止增长"作为完成信号；
///    - 最长等待 30 秒，超时返回已收集输出 + 引导。
/// 3. 用 [`crate::state::TerminalSession::snapshot_after`] 取"基准之后"的输出
///    窗口（只含本次命令的新增输出，不受缓冲中历史内容与折行影响），清理
///    命令回显与哨兵行，去 ANSI 后按 16 KiB 上限截断（超出附截断提示）。
///
/// 注意：**不能**以哨兵首次出现作为完成信号——命令回显行（PTY 回显
/// `cmd; echo SENTINEL`）在写入瞬间就会出现，此时命令可能仍在执行；
/// 若在此时返回，AI 拿到的会是空/部分输出（"终端有输出但 AI 分析不到"
/// 的主要根因）。
/// 用 POSIX 单引号包裹字符串（内部的 `'` 转义为 `'\''`）。
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// 共享终端里"实际写入的那一段命令文本"。
///
/// 单行命令原样写入；**多行命令 / heredoc** 用 `eval '<转义>'` 包成一条逻辑
/// 输入。原因（2026-11-25 审查 B1）：直接拼 `{cmd}; echo 哨兵` 时，heredoc 的
/// 结束符会被改写成 `EOF; echo 哨兵`，与正文的 `<<EOF` 不再配对 → shell 停在
/// 续行提示符 `>`，之后所有命令都被当成 heredoc 正文吞掉，终端事实上卡死。
/// 用 eval 包一层后，整段（含换行与 heredoc）先作为一个字符串被 shell 读完，
/// 再交给 eval 重新解析，结束符保持原样。
///
/// 只对多行命令启用：`eval` 是 POSIX shell 内建，Windows OpenSSH 默认的
/// PowerShell 下不存在——单行命令保持原写法以免破坏这类环境（多行 heredoc
/// 在那里本来就跑不通）。
pub fn visual_exec_text(cmd: &str) -> String {
    let cmd = cmd.trim_end_matches(['\n', '\r']);
    if !cmd.contains('\n') && !cmd.contains('\r') {
        return cmd.to_string();
    }
    // CRLF → LF：heredoc 的结束符必须与 `<<EOF` 声明的名字逐字节相同，行尾残留
    // 的 `\r` 会让 `EOF\r` 永远配不上（Windows 上复制来的多行命令很常见）。
    let normalized = cmd.replace("\r\n", "\n");
    format!("eval {}", shell_single_quote(&normalized))
}

/// 会把前台终端"占用"的交互式程序：不能写进用户的共享终端。
///
/// 写进共享 PTY 后，`top` / `less` / `tail -f` 之类会接管终端：哨兵 echo 永远
/// 等不到（30 秒超时），超时后它仍占着终端，下一条命令被当成它的输入
/// （2026-11-25 审查 B1）。这类命令改走独立连接（非交互 exec），让它们快速
/// 失败或正常输出，不再污染用户终端。
///
/// 识别按"主程序 + 参数形态"判断：`python script.py` / `bash deploy.sh` /
/// `mysql -e "…"` 这类带脚本或 `-c/-e` 的用法不算交互式。
pub fn is_interactive_command(cmd: &str) -> bool {
    let first_line = cmd.lines().next().unwrap_or("").trim();
    let tokens: Vec<&str> = first_line.split_whitespace().collect();
    // 跳过 sudo / env 之类的包装前缀。
    let mut i = 0;
    while i < tokens.len()
        && matches!(
            tokens[i].to_ascii_lowercase().as_str(),
            "sudo" | "doas" | "env" | "nohup" | "time" | "nice" | "command" | "exec"
        )
    {
        i += 1;
    }
    let Some(prog) = tokens.get(i) else {
        return false;
    };
    // `/usr/bin/top` → `top`
    let prog = prog.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
    let args: Vec<String> = tokens[i + 1..]
        .iter()
        .map(|a| a.to_ascii_lowercase())
        .collect();
    match prog.as_str() {
        // `top -b`（批处理模式）会打印一屏就退出，不算接管终端。
        "top" => !args.iter().any(|a| a == "-b" || a == "--batch"),
        // 全屏 / 分页类：进入即接管终端。
        "htop" | "atop" | "btop" | "less" | "more" | "most" | "vi" | "vim" | "nvim" | "view"
        | "nano" | "pico" | "emacs" | "watch" | "tmux" | "screen" | "mc" | "man" | "su" => true,
        // shell：无参数或只有选项（没有脚本文件）才是交互态。
        "bash" | "sh" | "zsh" | "fish" | "dash" | "ksh" | "pwsh" | "powershell" => {
            args.is_empty()
                || (args.iter().all(|a| a.starts_with('-'))
                    && !args.iter().any(|a| a == "-c" || a == "-command"))
        }
        // 解释器 / 数据库客户端：带 -c/-e 或脚本文件时是非交互执行。
        "python" | "python3" | "node" | "irb" | "php" | "ruby" | "sqlite3" | "mysql" | "psql"
        | "redis-cli" | "mongo" | "mongosh" => {
            !args
                .iter()
                .any(|a| a == "-c" || a == "-e" || a == "--eval" || a == "-q")
                && !args.iter().any(|a| {
                    a.ends_with(".py")
                        || a.ends_with(".js")
                        || a.ends_with(".sql")
                        || a.ends_with(".sh")
                })
        }
        // 跟随类：会一直占着终端直到用户中断。
        "tail" => args
            .iter()
            .any(|a| a == "-f" || a == "-F" || a.starts_with("-f") || a.contains("--follow")),
        "ping" | "ping6" => !args.iter().any(|a| a.starts_with("-c")),
        "journalctl" => args.iter().any(|a| a == "-f" || a == "--follow"),
        // 容器 / 编排：交互式 exec 或跟随日志。
        "docker" | "podman" | "nerdctl" | "kubectl" => {
            args.iter()
                .any(|a| a == "-it" || a == "-ti" || a == "--interactive")
                || (args.iter().any(|a| a == "logs")
                    && args.iter().any(|a| a == "-f" || a == "--follow"))
        }
        _ => false,
    }
}

/// 向共享终端写入原始字节（锁内只取写确认 receiver，锁外等待，1 秒超时）。
///
/// 用于超时后补发 Ctrl-C：`write_with_ack` 在本地终端的 PTY 管道满且子进程
/// 不读时会阻塞，不能在 terminals 锁内等待（与 [`exec_ssh_visual`] 同款处理）。
pub(crate) async fn write_terminal_raw(state: &AppState, session_id: &str, bytes: Vec<u8>) -> bool {
    let rx = {
        let terminals = state.terminals.lock();
        match terminals.get(session_id) {
            Some(s) => s.write_with_ack(bytes).ok(),
            None => None,
        }
    };
    match rx {
        Some(rx) => tokio::time::timeout(Duration::from_secs(1), rx).await.is_ok(),
        None => false,
    }
}

async fn exec_ssh_visual(state: &AppState, session_id: &str, command: &str) -> ToolResult {
    // 占用该终端：与 MCP 的 exec_ssh_terminal 共用同一把忙锁（忙时立即返回
    // 引导、不排队等待）。没有这把锁时，两个并发 AI 会话在同一终端上执行会
    // 互相污染：A 写入的哨兵/回显混进 B 的 snapshot_after 窗口，A 的输出
    // 可能回填给 B，命令输出张冠李戴。
    //
    // 占用经 Drop 守卫释放：AI 请求被"终止"（ai_stop → abort）时本函数的
    // future 在 await 点被整体丢弃，函数末尾的释放代码不会执行——守卫的
    // Drop 保证 abort/panic 路径也释放，否则该终端永久"正被占用"。
    let Some(_busy_guard) = state.try_lock_terminal(session_id) else {
        return ToolResult::err(
            "该终端正被占用（同请求的命令按顺序执行中，或另一 AI/MCP 会话正在\
             该终端执行），请等待当前命令完成后重试",
        );
    };
    exec_ssh_visual_unlocked(state, session_id, command).await
    // _busy_guard 在此 drop（正常返回 / 错误 / 超时 / abort / panic 均释放）。
}

/// [`exec_ssh_visual`] 的执行主体（调用方已持有该终端的 busy 占用）。
async fn exec_ssh_visual_unlocked(state: &AppState, session_id: &str, command: &str) -> ToolResult {
    use rand::Rng;

    // 生成唯一哨兵（避免与正常输出撞车）。哨兵只用于完成检测；内容提取
    // 走"写入点偏移"窗口，不依赖哨兵行在快照中的位置。
    let nonce: u64 = rand::thread_rng().gen();
    let sentinel = format!("__XTERM_DONE_{nonce:x}__");

    // 构造实际执行的命令：原命令 + 哨兵 echo。
    // 用 `;` 连接（无论原命令成功与否哨兵都会输出），保证能检测到完成。
    // 多行 / heredoc 用 `eval '…'` 包成一条逻辑输入（见 [`visual_exec_text`]）：
    // 否则结束符会被拼成 `EOF; echo 哨兵`，heredoc 失配后 shell 停在续行提示符，
    // 之后的命令全被当正文吞掉（2026-11-25 审查 B1）。
    let cmd = command.trim_end_matches(['\n', '\r']);
    let exec_text = visual_exec_text(cmd);
    let wrapped = format!("{exec_text}; echo {sentinel}\n");

    // 写入 PTY 前记录累计字节基准（同一把锁内先记基准再写，保证命令回显
    // 与输出都落在基准之后的窗口里）。
    // 按终端编码设置转码（GBK 等远端下中文命令不乱码；哨兵为 ASCII 恒等）。
    // 在 terminals 锁**外**读取设置并转码，避免 terminals → settings_cache
    // 的锁嵌套。
    let write_bytes = {
        let label = crate::config::settings_load_inner(state)
            .map(|s| s.terminal.encoding)
            .unwrap_or_default();
        crate::encoding::encode_input(&label, wrapped.as_bytes())
    };
    // 锁内只记基准 + 取写确认 receiver：本地终端的同步写在 PTY 管道满且子进程
    // 不读时会无限阻塞，发生在 terminals 锁内会连锁冻结所有终端命令。
    // 锁外等待写完成（15s 超时兜底）。
    let (base, ack_rx) = {
        let terminals = state.terminals.lock();
        match terminals.get(session_id) {
            Some(ssh) => {
                let base = ssh.total_output_bytes();
                match ssh.write_with_ack(write_bytes) {
                    Ok(rx) => (base, rx),
                    Err(e) => return ToolResult::err(format!("写入终端失败: {e}")),
                }
            }
            None => return ToolResult::err(format!("终端会话 {session_id} 不存在")),
        }
    };
    match tokio::time::timeout(Duration::from_secs(15), ack_rx).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => return ToolResult::err("终端 reader 已退出，写入未确认"),
        Err(_) => {
            return ToolResult::err(
                "写入终端超时（15 秒），终端可能已卡死，建议断开重连",
            )
        }
    }

    // 轮询等待命令执行完毕（最长 30 秒）。
    // 完成信号：
    // - 哨兵出现 ≥2 次：命令回显行与 echo 输出行都已出现，命令已结束；
    // - 哨兵只出现 1 次且**不在回显行**（无回显 shell、长命令折行拆断回显
    //   行内的哨兵、或回显行已滚出环形缓冲），且输出停止增长一段时间：
    //   echo 输出行即唯一哨兵，输出停止即视为结束；
    // - 其它情况继续等待。哨兵在回显行里的特征：PTY 回显的是包装后的
    //   `cmd; echo SENTINEL`，整行包含 `echo <SENTINEL>`；真正的 echo 输出行
    //   则只是哨兵本身，二者由此区分。
    let echo_marker = format!("echo {sentinel}");
    const POLL_INTERVAL: Duration = Duration::from_millis(200);
    /// 哨兵出现且输出停止后，视为执行完成的静默宽限时间。
    const SILENCE_GRACE: Duration = Duration::from_secs(1);
    /// 可视化执行等待哨兵的总超时。文案直接引用本常量，防止再出现
    /// "deadline 是 30s、提示却说 180 秒"的口径漂移误导模型。
    const VISUAL_EXEC_TIMEOUT: Duration = Duration::from_secs(30);
    let deadline = std::time::Instant::now() + VISUAL_EXEC_TIMEOUT;
    #[allow(unused_assignments)]
    let mut snapshot = String::new();
    let mut last_total = 0usize;
    let mut silence_since = std::time::Instant::now();
    loop {
        tokio::time::sleep(POLL_INTERVAL).await;
        // 输出未增长时跳过 full_snapshot：无新字节则哨兵状态不可能变化，
        // 直接复用上一轮结论——长命令挂起/等待输入期间，把轮询的锁内重活
        // （256KiB 环形缓冲全量拷贝 + 全串哨兵扫描）降为一次计数读取。
        let (snap, total) = {
            let terminals = state.terminals.lock();
            match terminals.get(session_id) {
                Some(ssh) => {
                    let total = ssh.total_output_bytes();
                    if total == last_total {
                        (None, total)
                    } else {
                        (Some(ssh.full_snapshot()), total)
                    }
                }
                None => return ToolResult::err("终端会话已断开"),
            }
        };
        if let Some(s) = snap {
            snapshot = s;
        }

        let occurrences = snapshot.matches(&sentinel).count();
        // 常规 shell：回显行 + echo 输出行都出现 → 命令已结束。
        if occurrences >= 2 {
            break;
        }
        // 无回显 shell / 回显行已滚出缓冲：哨兵只出现一次（echo 输出行），
        // 且输出停止增长一段时间 → 命令已结束。
        if occurrences == 1
            && !sentinel_in_echo_line(&snapshot, &sentinel, &echo_marker)
            && total == last_total
            && silence_since.elapsed() >= SILENCE_GRACE
        {
            break;
        }
        // 输出仍在增长 → 重置静默计时。
        if total != last_total {
            silence_since = std::time::Instant::now();
        }
        last_total = total;

        if std::time::Instant::now() >= deadline {
            // 超时：先补发 Ctrl-C，把仍在运行的前台程序（top/less/tail -f 等）
            // 打断——不发的话它继续占着共享终端，下一条命令会被当成它的输入，
            // 终端只能靠用户手动 Ctrl-C 恢复（2026-11-25 审查 B1）。
            let interrupted = write_terminal_raw(state, session_id, vec![0x03]).await;
            if interrupted {
                // 给 shell 一点时间回显 ^C 并回到提示符，再取窗口。
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            // 返回基准之后已收集的输出（可能命令还在跑或卡住等输入）。
            let (window, overflow) = {
                let terminals = state.terminals.lock();
                match terminals.get(session_id) {
                    Some(ssh) => ssh.snapshot_after(base),
                    None => return ToolResult::err("终端会话已断开"),
                }
            };
            let cleaned = strip_ansi(&window);
            let mut result = format!(
                "命令已写入终端执行，但 {} 秒内未检测到执行完成（命令可能仍在运行、\
                 等待输入，或终端当前不在 shell 提示符）。{}**不要盲目重发同一命令**\
                 （命令可能仍在终端里跑，重发会重复执行）。\n目前捕获到的输出：\n{}\n\
                 （如需终端当前完整输出，可调用 terminal_snapshot）",
                VISUAL_EXEC_TIMEOUT.as_secs(),
                if interrupted {
                    "已向终端发送 Ctrl-C 尝试中断它。"
                } else {
                    ""
                },
                truncate_output(&cleaned, MAX_EXEC_OUTPUT_BYTES)
            );
            if overflow {
                result.push_str(&output_overflow_note());
            }
            return ToolResult::ok(result);
        }
    }

    // 取"写入点之后"的输出窗口，清掉命令回显与哨兵行，去 ANSI 后截断（附提示）。
    let (window, overflow) = {
        let terminals = state.terminals.lock();
        match terminals.get(session_id) {
            Some(ssh) => ssh.snapshot_after(base),
            None => return ToolResult::err("终端会话已断开"),
        }
    };
    let cleaned = clean_window(&strip_ansi(&window), &exec_text, &sentinel);
    let mut result = truncate_output(&cleaned, MAX_EXEC_OUTPUT_BYTES);
    if overflow {
        result.push_str(&output_overflow_note());
    }
    ToolResult::ok(result)
}

/// 判断哨兵在快照中的出现位置是否位于"命令回显行"。
///
/// 命令写入 PTY 的瞬间，shell 会把包装后的 `cmd; echo SENTINEL` 回显成一行
/// 输出（该行含 `echo <SENTINEL>` 标记）；而 echo 的实际输出行（哨兵本身）
/// 只在命令执行完毕后出现。据此区分"命令还在跑"与"命令已结束"，
/// 避免把回显行误当作完成信号。`mcp::exec` 的终端绑定执行复用此函数。
pub fn sentinel_in_echo_line(snapshot: &str, sentinel: &str, echo_marker: &str) -> bool {
    let Some(pos) = snapshot.find(sentinel) else {
        return false;
    };
    let line_start = snapshot[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_end = snapshot[pos..]
        .find('\n')
        .map(|i| pos + i)
        .unwrap_or(snapshot.len());
    snapshot[line_start..line_end].contains(echo_marker)
}

/// 清理命令执行窗口：去掉末尾哨兵行（含其后的提示符）与开头的命令回显。
///
/// [`crate::state::TerminalSession::snapshot_after`] 返回的窗口从"命令写入点"
/// 开始，结构为：
/// `[命令回显(可能折行)] [命令输出] [哨兵输出行] [下一个提示符]`
///
/// - 在最后一个含完整哨兵的位置截断：去掉哨兵行与提示符；若输出无尾随换行
///   （printf/echo -n/进度条），哨兵与输出粘在同一行，截到哨兵之前可保住
///   粘在行内的输出。
/// - 开头回显按"写入原文（跳过折行产生的 CR/LF）"做字符级前缀匹配，匹配
///   成功则整块移除；不匹配（无回显 shell、heredoc 等特殊回显）则保留原样。
pub fn clean_window(window: &str, cmd: &str, sentinel: &str) -> String {
    // 1. 在最后一个完整哨兵处截断（哨兵之后只有提示符，一并去掉）。
    let mut text = match window.rfind(sentinel) {
        Some(pos) => window[..pos].to_string(),
        None => window.to_string(),
    };
    // 2. 回显剥离：把写入原文（cmd; echo SENTINEL）与窗口开头逐字符比对，
    //    折行产生的 CR/LF 跳过；整条比对完即回显块结束，剩余部分为命令输出。
    let expect: Vec<char> = format!("{cmd}; echo {sentinel}").chars().collect();
    let chars: Vec<char> = text.chars().collect();
    let mut idx = 0;
    let mut i = 0;
    while i < chars.len() && idx < expect.len() {
        // 期望串里的换行按"回显里的真实换行"处理，直接跨过（多行命令）。
        if expect[idx] == '\r' || expect[idx] == '\n' {
            idx += 1;
            continue;
        }
        match chars[i] {
            // 窗口里的 CR/LF 可能是折行产生，也可能是回显里的真实换行，跳过。
            '\r' | '\n' => i += 1,
            c if c == expect[idx] => {
                idx += 1;
                i += 1;
            }
            // 回显不匹配（无回显 shell / 特殊回显）：放弃剥离，返回去尾后的窗口。
            _ => return text,
        }
    }
    if idx == expect.len() {
        // 回显块末尾即写入命令结尾的换行，一并跳过。
        while i < chars.len() && (chars[i] == '\r' || chars[i] == '\n') {
            i += 1;
        }
        text = chars[i..].iter().collect();
    }
    text
}

/// 输出超过环形缓冲容量时的提示（附给模型，避免把残缺窗口当完整结果）。
pub fn output_overflow_note() -> String {
    format!(
        "\n[提示：本次输出超过终端环形缓冲容量（{} 字节），窗口开头部分已丢失；\
         如需完整内容可拆分命令或调用 terminal_snapshot]",
        crate::ssh::session::OUTPUT_BUFFER_CAP
    )
}

/// 取 `s` 不超过 `max_bytes` 的最长前缀，截断点落在字符边界上。
/// 返回 `(前缀, 是否发生了截断)`。
pub fn cut_at_char_boundary(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

/// 截断输出到指定字节数，超出则保留开头，并附**面向模型**的截断提示。
///
/// 提示含原始字节数，并引导模型用 `terminal_snapshot` 获取更完整内容——
/// 否则模型会把截断后的输出误当作命令的完整结果。
pub fn truncate_output(s: &str, max_bytes: usize) -> String {
    let (head, cut) = cut_at_char_boundary(s, max_bytes);
    if !cut {
        return s.to_string();
    }
    format!(
        "{}…\n[输出已截断：共 {} 字节，仅保留开头部分；如需更完整内容可调用 terminal_snapshot]",
        head,
        s.len()
    )
}

/// MCP 服务端用的截断：截到 [`EXEC_OUTPUT_CAP`] 字节（字符边界上），提示里不提
/// AI 工具名。MCP 的 exec 与堡垒机执行共用。
pub fn truncate_output_for_mcp(s: &str) -> String {
    let (head, cut) = cut_at_char_boundary(s, EXEC_OUTPUT_CAP);
    if !cut {
        return s.to_string();
    }
    format!(
        "{}\n... [输出已截断：共 {} 字节，仅保留开头部分]",
        head,
        s.len()
    )
}

/// 独立连接的 `exec_ssh` 从 channel 收集到的结果。
#[derive(Debug)]
pub struct ExecOutput {
    /// 原始输出（去 ANSI 之前），最多 [`EXEC_OUTPUT_CAP`] 字节。
    pub raw: Vec<u8>,
    /// 远端退出码。输出超限、提前停止读取时还没等到，为 `None`。
    pub exit_code: Option<u32>,
    /// 输出是否超过上限（被截断）。
    pub overflow: bool,
}

/// 独立连接的 `exec_ssh`（AI 工具与 MCP exec 共用）：循环 `channel.wait()`
/// 收集 Data / ExtendedData，直到 EOF / Close。
///
/// 累计到 [`EXEC_OUTPUT_CAP`] 即停止读取（软截断：跟随输出的命令如 `tail -f`、
/// `yes` 否则会拖到整体超时），此时退出码尚未收到。
pub async fn collect_exec_output(channel: &mut russh::Channel<russh::client::Msg>) -> ExecOutput {
    use russh::ChannelMsg;
    let mut out = ExecOutput {
        raw: Vec::new(),
        exit_code: None,
        overflow: false,
    };
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Data { ref data }) => {
                push_capped(&mut out.raw, data, &mut out.overflow)
            }
            Some(ChannelMsg::ExtendedData { ref data, .. }) => {
                push_capped(&mut out.raw, data, &mut out.overflow)
            }
            Some(ChannelMsg::ExitStatus { exit_status }) => out.exit_code = Some(exit_status),
            Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
            Some(_) => {}
        }
        if out.overflow {
            break;
        }
    }
    out
}

/// 往累计缓冲里追加一段输出；装不下的部分丢弃，并把 `overflow` 置位。
///
/// 只有「确实有输出被丢弃」才算超限：累计恰好等于上限、之后再没有数据时不算。
fn push_capped(raw: &mut Vec<u8>, data: &[u8], overflow: &mut bool) {
    if *overflow {
        return;
    }
    let room = EXEC_OUTPUT_CAP - raw.len();
    if data.len() <= room {
        raw.extend_from_slice(data);
        return;
    }
    raw.extend_from_slice(&data[..room]);
    *overflow = true;
    // 截断点若落在一个 UTF-8 字符中间（被丢弃的部分以续字节 10xxxxxx 开头），
    // 把缓冲末尾这个残缺字符整段去掉，避免解码出替换符。
    if data[room] & 0xC0 == 0x80 {
        while raw.last().is_some_and(|b| b & 0xC0 == 0x80) {
            raw.pop();
        }
        raw.pop();
    }
}

/// 把 [`collect_exec_output`] 的结果整理成回给调用方的文本：去 ANSI、超限提示、
/// 退出码。超限提示必须出现——模型和 MCP 客户端据此才知道结果不完整。
pub fn render_exec_output(out: ExecOutput) -> String {
    let mut text = strip_ansi(&String::from_utf8_lossy(&out.raw));
    if out.overflow {
        text.push_str(&format!(
            "\n... [输出已截断：超过 {} 字节上限，已停止读取后面的输出，退出码未知；\
             如需完整结果请缩小命令范围，或把输出重定向到文件后再查看]",
            EXEC_OUTPUT_CAP
        ));
    }
    if let Some(code) = out.exit_code.filter(|code| *code != 0) {
        text.push_str(&format!("\n[exit: {code}]"));
    }
    text
}

/// 日志截断：SQL/命令原文可能含敏感数据（INSERT/UPDATE 的明文值），
/// 日志只保留前 `max` 个字符，避免凭据随日志落盘。
fn truncate_log(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let head: String = s.chars().take(max).collect();
        format!("{head}…")
    }
}

/// terminal_snapshot：取指定终端最近输出。
fn terminal_snapshot(state: &AppState, args: &Value) -> ToolResult {
    let session_id = match args.get("sessionId").and_then(Value::as_str) {
        Some(s) => s,
        None => return ToolResult::err("terminal_snapshot 缺少 sessionId"),
    };
    // maxBytes 上限放开到环形缓冲容量（默认 16 KiB），模型可按需申请更多。
    let max_bytes = args
        .get("maxBytes")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).min(SNAPSHOT_MAX_BYTES))
        .unwrap_or(SNAPSHOT_DEFAULT_BYTES);

    let terminals = state.terminals.lock();
    match terminals.get(session_id) {
        Some(s) => {
            let snap = s.snapshot(max_bytes);
            ToolResult::ok(snap)
        }
        None => ToolResult::err(format!("找不到终端会话 {session_id}")),
    }
}

/// exec_sql：在指定数据库连接（MySQL / PostgreSQL）上执行 SQL。
///
/// 写操作（INSERT/UPDATE/DELETE/DDL）由调用方在确认阶段把关（前端弹二次确认）；
/// 此函数本身只在用户已批准后才会被调用，故直接执行。
///
/// `visualization` 为 true（SQL 终端可视化开启）时，执行后额外 emit
/// `ai:sql_result` 事件，携带结构化结果（columns/rows/affected/elapsed/error），
/// 前端 SQL 控制台据此把 SQL 与结果回显进输出流（命令行模式）。
async fn exec_sql(
    app: &AppHandle,
    state: &AppState,
    args: &Value,
    visualization: bool,
    request_id: &str,
) -> ToolResult {
    let (conn_id, sql) = match (
        args.get("dbConnId").and_then(Value::as_str),
        args.get("sql").and_then(Value::as_str),
    ) {
        (Some(c), Some(s)) => (c.to_string(), s.to_string()),
        _ => return ToolResult::err("exec_sql 缺少 dbConnId 或 sql"),
    };
    // limit 必须钳制：模型可传任意大值，执行层会按它预分配行缓冲，
    // 无上限时一次调用就能把进程 abort 掉（见 database::MAX_QUERY_ROWS）。
    let limit = crate::database::clamp_limit(args.get("limit").and_then(Value::as_u64));

    log::info!(
        "[agent] exec_sql 开始：连接 {conn_id}，可视化 {}，SQL：{}",
        if visualization { "是" } else { "否" },
        truncate_log(&sql, 200)
    );

    // 取出 conn 句柄（enum 克隆；并发下不会与用户操作互相 remove/insert 竞争）。
    let conn = {
        let map = state.db_conns.lock();
        match map.get(&conn_id) {
            Some(c) => c.clone(),
            None => {
                return ToolResult::err(format!("找不到数据库连接 {conn_id}"));
            }
        }
    };

    // USE 语句拦截：与 db_exec_sql 一致——AI 生成的 `USE xxx` 不能直接发给
    // MySQL（prepared 协议不支持 USE，MySQL 1295）；PG 没有 USE 语句。统一走
    // use_database：MySQL 记录 current_db，PG 换库重连。
    if let Some(use_db) = crate::database::mysql::parse_use_statement(&sql) {
        return match conn.use_database(use_db.as_deref()).await {
            Ok(()) => ToolResult::ok(match use_db {
                Some(db) => format!("已切换到数据库 `{db}`"),
                None => "USE 语句缺少库名".into(),
            }),
            Err(e) => ToolResult::err(e.to_string()),
        };
    }

    let started = std::time::Instant::now();
    // 执行（MySQL 自动落在连接的当前库上；PG 的库在连接层已确定）。
    //
    // 必须加超时：SQL 在并发工具段执行并持有全局并发许可，一条挂死语句
    //（`SELECT SLEEP(3600)`、锁等待、无索引大表扫描）会把整个 agent 会话
    // 卡到用户手动"终止"，白名单模式下还可能是提示注入诱导发起的。
    let res = match timeout(SQL_EXEC_TIMEOUT, conn.execute(&sql, limit)).await {
        Ok(r) => r,
        Err(_) => Err(AppError::Storage(format!(
            "SQL 执行超过 {} 秒已中止，请缩小查询范围或分批执行",
            SQL_EXEC_TIMEOUT.as_secs()
        ))),
    };
    let elapsed_ms = started.elapsed().as_millis() as u64;

    // SQL 终端可视化：把结构化结果回显给 SQL 控制台（命令行模式）。
    if visualization {
        let (columns, rows, affected, truncated, error) = match &res {
            Ok(qr) => (
                qr.columns.clone(),
                qr.rows.clone(),
                qr.affected,
                qr.truncated,
                None,
            ),
            Err(e) => (
                Vec::new(),
                Vec::new(),
                0u64,
                false,
                Some(format!("SQL 执行失败: {e}")),
            ),
        };
        crate::events::emit(
            app,
            crate::events::AI_SQL_RESULT,
            crate::events::AiSqlResultEvent {
                request_id: request_id.to_string(),
                db_conn_id: conn_id.clone(),
                sql: sql.clone(),
                columns,
                rows,
                affected,
                truncated,
                elapsed_ms,
                error,
            },
        );
    }

    match res {
        Ok(qr) => ToolResult::ok(format_query_result(&qr)),
        Err(e) => ToolResult::err(format!("SQL 执行失败: {e}")),
    }
}

/// list_db_tables：列出当前库的表，返回表名列表。
async fn list_db_tables(state: &AppState, args: &Value) -> ToolResult {
    let conn_id = match args.get("dbConnId").and_then(Value::as_str) {
        Some(c) => c.to_string(),
        None => return ToolResult::err("list_db_tables 缺少 dbConnId"),
    };
    let conn = {
        let map = state.db_conns.lock();
        match map.get(&conn_id) {
            Some(c) => c.clone(),
            None => return ToolResult::err(format!("找不到数据库连接 {conn_id}")),
        }
    };
    // 带当前库执行（MySQL SHOW TABLES / PG information_schema，PG 表名带
    // schema 前缀，如 public.users）。加超时防止挂死占满并发许可。
    let res = match timeout(SQL_EXEC_TIMEOUT, conn.list_tables(None)).await {
        Ok(r) => r,
        Err(_) => {
            return ToolResult::err(format!(
                "列出表超过 {} 秒已中止",
                SQL_EXEC_TIMEOUT.as_secs()
            ))
        }
    };

    match res {
        Ok(tables) => {
            ToolResult::ok(format!("共 {} 张表：\n{}", tables.len(), tables.join("\n")))
        }
        Err(e) => ToolResult::err(format!("列出表失败: {e}")),
    }
}

/// describe_table：返回表的列结构（结构化文本）。
async fn describe_table(state: &AppState, args: &Value) -> ToolResult {
    let (conn_id, table) = match (
        args.get("dbConnId").and_then(Value::as_str),
        args.get("table").and_then(Value::as_str),
    ) {
        (Some(c), Some(t)) => (c.to_string(), t.to_string()),
        _ => return ToolResult::err("describe_table 缺少 dbConnId 或 table"),
    };

    let conn = {
        let map = state.db_conns.lock();
        match map.get(&conn_id) {
            Some(c) => c.clone(),
            None => return ToolResult::err(format!("找不到数据库连接 {conn_id}")),
        }
    };
    // 标识符校验与限定名拼接由 describe_table 内部按方言处理
    // （MySQL `db.table` / PG `schema.table`）。
    let res = match timeout(SQL_EXEC_TIMEOUT, conn.describe_table(&table)).await {
        Ok(r) => r,
        Err(_) => {
            return ToolResult::err(format!(
                "查看表结构超过 {} 秒已中止",
                SQL_EXEC_TIMEOUT.as_secs()
            ))
        }
    };

    match res {
        Ok(qr) => ToolResult::ok(format_query_result(&qr)),
        Err(e) => ToolResult::err(format!("查看表结构失败: {e}")),
    }
}

// ===========================================================================
// 本地文件读写工具（工作目录沙箱）
// ===========================================================================

/// 取指定助手域的工作目录（设置页配置）。未配置返回 None。
fn workspace_dir_for(state: &AppState, domain: &str) -> Option<String> {
    let settings = crate::config::settings_load_inner(state).ok()?;
    settings.ai.file_access.workspace_dirs.get(domain).cloned()
}

/// 把"相对工作目录"的路径解析为沙箱内绝对路径。
///
/// 安全规则：
/// 1. 拒绝绝对路径与含 `..` 组分的路径；
/// 2. 工作目录 canonicalize（解析 symlink，统一实际大小写）；
/// 3. 目标已存在 → canonicalize 全路径后必须位于工作目录内（防 symlink 逃逸）；
/// 4. 目标不存在（写新文件）→ 父目录 canonicalize 校验，文件名直接拼接。
fn resolve_workspace_path(workspace: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err("path 必须是相对工作目录的路径，不允许绝对路径".into());
    }
    if rel_path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("path 不允许包含 `..`（不能逃逸工作目录）".into());
    }
    let ws = workspace
        .canonicalize()
        .map_err(|e| format!("工作目录不可访问: {e}"))?;
    let joined = ws.join(rel_path);
    // 目标已存在：canonicalize 后校验前缀（可解析 symlink，防逃逸）。
    if joined.exists() {
        let real = joined
            .canonicalize()
            .map_err(|e| format!("解析路径失败: {e}"))?;
        if !real.starts_with(&ws) {
            return Err("路径超出工作目录范围，已拒绝".into());
        }
        return Ok(real);
    }
    // 目标不存在（写新文件）：父目录必须存在且在工作目录内。
    let parent = joined.parent().unwrap_or(&ws);
    if !parent.exists() {
        return Err(format!("父目录不存在: {}", parent.display()));
    }
    let real_parent = parent
        .canonicalize()
        .map_err(|e| format!("解析父目录失败: {e}"))?;
    if !real_parent.starts_with(&ws) {
        return Err("路径超出工作目录范围，已拒绝".into());
    }
    let name = joined
        .file_name()
        .ok_or_else(|| "无效的文件名".to_string())?;
    Ok(real_parent.join(name))
}

/// read_file：读取工作目录内文本文件（≤1 MiB）。
fn read_file(state: &AppState, args: &Value, domain: &str) -> ToolResult {
    let rel = match args.get("path").and_then(Value::as_str) {
        Some(p) => p,
        None => return ToolResult::err("read_file 缺少 path 参数"),
    };
    let ws = match workspace_dir_for(state, domain) {
        Some(w) => w,
        None => {
            return ToolResult::err(
                "当前助手未配置工作目录：请在设置页开启「本地文件读写」并选择工作目录",
            );
        }
    };
    let path = match resolve_workspace_path(Path::new(&ws), rel) {
        Ok(p) => p,
        Err(e) => return ToolResult::err(e),
    };
    if !path.is_file() {
        return ToolResult::err(format!("{} 不是文件", path.display()));
    }
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(e) => return ToolResult::err(format!("读取文件信息失败: {e}")),
    };
    if meta.len() > MAX_FILE_READ_BYTES as u64 {
        return ToolResult::err(format!(
            "文件过大（{} 字节，上限 {} 字节）。请先手动拆分/截取后再让 AI 读取",
            meta.len(),
            MAX_FILE_READ_BYTES
        ));
    }
    let data = match std::fs::read(&path) {
        Ok(d) => d,
        Err(e) => return ToolResult::err(format!("读取文件失败: {e}")),
    };
    // 二进制检测：含 NUL 字节即视为二进制，拒绝（防止把乱码/图片内容塞给模型）。
    if data.contains(&0) {
        return ToolResult::err("二进制文件不支持读取，仅支持文本文件");
    }
    let text = String::from_utf8_lossy(&data);
    ToolResult::ok(format!(
        "文件 {}（{} 字节）内容：\n{}",
        path.display(),
        data.len(),
        text
    ))
}

/// write_file：把文本写入工作目录内文件（覆盖已有文件在上层被标记危险）。
fn write_file(state: &AppState, args: &Value, domain: &str) -> ToolResult {
    let (rel, content) = match (
        args.get("path").and_then(Value::as_str),
        args.get("content").and_then(Value::as_str),
    ) {
        (Some(p), Some(c)) => (p, c),
        _ => return ToolResult::err("write_file 缺少 path 或 content 参数"),
    };
    let ws = match workspace_dir_for(state, domain) {
        Some(w) => w,
        None => {
            return ToolResult::err(
                "当前助手未配置工作目录：请在设置页开启「本地文件读写」并选择工作目录",
            );
        }
    };
    if content.len() > MAX_FILE_WRITE_BYTES {
        return ToolResult::err(format!(
            "内容过大（{} 字节，上限 {} 字节）",
            content.len(),
            MAX_FILE_WRITE_BYTES
        ));
    }
    let path = match resolve_workspace_path(Path::new(&ws), rel) {
        Ok(p) => p,
        Err(e) => return ToolResult::err(e),
    };
    // 原子写入：先写同目录临时文件再 rename。`std::fs::write` 是先截断再写，
    // 磁盘满/权限中断/进程被杀时原文件已被截成半截内容且无备份提示。
    // 同目录 rename 在同一文件系统内是原子的（json_store::write_json 同理）。
    //
    // 目标是目录（path 为空/指向已有子目录）时提前拒绝：否则临时文件会建在
    // 其父目录（工作目录之外）再因 rename 到目录而失败，白写一次。
    if path.is_dir() {
        return ToolResult::err(format!("{} 是目录，不能写入文件", path.display()));
    }
    // 临时名带随机后缀：同一轮多个工具调用是并行执行的，两个调用写同一路径
    // 时固定名会让它们互相覆盖对方的内容（都报"已写入"，先写者静默丢失）。
    let unique = uuid::Uuid::new_v4().simple().to_string();
    let tmp = path.with_file_name(format!(
        ".{}.xterm-tmp-{}-{}",
        path.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".into()),
        std::process::id(),
        &unique[..8]
    ));
    // 覆盖已有文件时保留其权限：rename 换的是 inode，新文件按 umask 重建。
    // Unix 上 0600 的私钥/配置文件不能因为改写而变成 0644；Windows 上保留
    // 只读属性。ACL 无法用 std 完整复制，但至少不把显式 mode 抹掉。
    let existing_perms = std::fs::metadata(&path).ok().map(|m| m.permissions());
    if let Err(e) = std::fs::write(&tmp, content) {
        let _ = std::fs::remove_file(&tmp);
        return ToolResult::err(format!("写入失败: {e}"));
    }
    if let Some(perms) = existing_perms {
        let _ = std::fs::set_permissions(&tmp, perms);
    }
    match std::fs::rename(&tmp, &path) {
        Ok(()) => ToolResult::ok(format!(
            "已写入 {}（{} 字节）",
            path.display(),
            content.len()
        )),
        Err(e) => {
            // rename 失败（跨盘/目标被占用）：清理临时文件，回退到直接覆盖。
            let _ = std::fs::remove_file(&tmp);
            match std::fs::write(&path, content) {
                Ok(()) => ToolResult::ok(format!(
                    "已写入 {}（{} 字节）",
                    path.display(),
                    content.len()
                )),
                Err(e2) => ToolResult::err(format!("写入失败: {e}（回退写入也失败: {e2}）")),
            }
        }
    }
}

/// list_files：列出工作目录（或相对其的子目录）内的条目。
fn list_files(state: &AppState, args: &Value, domain: &str) -> ToolResult {
    let rel = args.get("path").and_then(Value::as_str).unwrap_or("");
    let ws = match workspace_dir_for(state, domain) {
        Some(w) => w,
        None => {
            return ToolResult::err(
                "当前助手未配置工作目录：请在设置页开启「本地文件读写」并选择工作目录",
            );
        }
    };
    let dir = match resolve_workspace_path(Path::new(&ws), rel) {
        Ok(p) => p,
        Err(e) => return ToolResult::err(e),
    };
    if !dir.is_dir() {
        return ToolResult::err(format!("{} 不是目录", dir.display()));
    }
    let rd = match std::fs::read_dir(&dir) {
        Ok(r) => r,
        Err(e) => return ToolResult::err(format!("列出目录失败: {e}")),
    };
    let mut lines: Vec<String> = Vec::new();
    let mut count = 0usize;
    for entry in rd {
        if count >= MAX_LIST_ENTRIES {
            lines.push(format!("…（条目过多，仅显示前 {MAX_LIST_ENTRIES} 项）"));
            break;
        }
        let Ok(e) = entry else { continue };
        count += 1;
        let name = e.file_name().to_string_lossy().to_string();
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir {
            lines.push(format!("[目录] {name}/"));
        } else {
            let size = e.metadata().map(|m| m.len()).unwrap_or(0);
            lines.push(format!("{name}（{} 字节）", size));
        }
    }
    if lines.is_empty() {
        lines.push("（空目录）".into());
    }
    ToolResult::ok(format!("目录 {}：\n{}", dir.display(), lines.join("\n")))
}

// ===========================================================================
// 任务清单工具（todo_write）
// ===========================================================================

/// 任务状态合法取值（与工具 JSON Schema 的 enum 一致）。
const TODO_STATUSES: [&str; 3] = ["pending", "in_progress", "completed"];

/// todo_write 执行器：校验参数 → emit `ai:todo` 事件（整表）→ 返回 counts 摘要。
///
/// 清单状态本身不落后端（前端按会话持有、按事件流 last-write-wins 更新），
/// 因此本函数无持久副作用；校验失败返回错误，由编排层回填给模型。
fn execute_todo_write(app: &AppHandle, request_id: &str, args: &Value) -> ToolResult {
    let items = match validate_todo_list(args) {
        Ok(items) => items,
        Err(e) => return ToolResult::err(e),
    };
    // 校验通过才 emit（失败的事件不携带，前端清单保持不变）。
    crate::events::emit(
        app,
        crate::events::AI_TODO,
        crate::events::AiTodoEvent {
            request_id: request_id.to_string(),
            todos: items.clone(),
        },
    );
    let counts = |s: &str| items.iter().filter(|t| t.status == s).count();
    let n = items.len();
    let mut text = format!(
        "任务清单已更新（共 {n} 项：待办 {} · 进行中 {} · 已完成 {}）",
        counts("pending"),
        counts("in_progress"),
        counts("completed")
    );
    // 完成自动收敛（借鉴 dsh goal 的 concludeTurn 思想）：清单全部完成（或清空）
    // 时附加收尾提醒，避免模型在任务已完成后继续空转调用工具浪费轮次/token。
    // 两种终态文案区分：全部完成 vs 清空清单（清空也可能是"放弃任务"）。
    let all_done = !items.is_empty() && counts("completed") == n;
    if all_done {
        text.push_str(
            "\n（所有任务已完成。如已无其他工作，请直接给出最终总结并结束，不要再调用工具。）",
        );
    } else if n == 0 {
        text.push_str(
            "\n（任务清单已清空。如已无其他工作，请直接给出最终总结并结束，不要再调用工具。）",
        );
    }
    ToolResult::ok(text)
}

/// 校验 todo_write 参数并归一化为事件项列表（纯函数，便于单元测试）。
///
/// 规则：todos 必须是数组（≤50 项）；每项 content 非空且不重复；status 必须是
/// pending / in_progress / completed 之一。返回 Err(可读错误信息)。
fn validate_todo_list(args: &Value) -> Result<Vec<crate::events::AiTodoItem>, String> {
    let Some(todos) = args.get("todos").and_then(Value::as_array) else {
        return Err("todo_write 缺少 todos 参数（必须是数组）".into());
    };
    if todos.len() > 50 {
        return Err("任务清单过长（上限 50 项）".into());
    }
    let mut items: Vec<crate::events::AiTodoItem> = Vec::with_capacity(todos.len());
    let mut seen: HashSet<String> = HashSet::new();
    for (i, t) in todos.iter().enumerate() {
        let content = match t.get("content").and_then(Value::as_str) {
            Some(c) => c.trim(),
            None => return Err(format!("第 {} 项缺少 content（必须是非空字符串）", i + 1)),
        };
        if content.is_empty() {
            return Err(format!("第 {} 项的 content 为空", i + 1));
        }
        if !seen.insert(content.to_string()) {
            return Err(format!("任务内容重复：{content}"));
        }
        let status = match t.get("status").and_then(Value::as_str) {
            Some(s) if TODO_STATUSES.contains(&s) => s.to_string(),
            Some(s) => {
                return Err(format!(
                    "第 {} 项的 status `{s}` 非法（可选：pending / in_progress / completed）",
                    i + 1
                ));
            }
            None => return Err(format!("第 {} 项缺少 status", i + 1)),
        };
        items.push(crate::events::AiTodoItem {
            content: content.to_string(),
            status,
        });
    }
    Ok(items)
}

// ===========================================================================
// 技能加载工具（load_skill）
// ===========================================================================

/// load_skill 执行器：加载一条技能的完整内容（只读，无副作用）。
///
/// 两个来源依次查找：
/// 1. **对话总结技能**：与前端 settings.json 同源（`ai.skills`，前端保存、后端
///    读取），按「标题精确匹配」，只在该技能所属 domain + enabled 时可用（与前端
///    目录注入的过滤规则一致）；
/// 2. **本地技能**：设置页配置的技能目录（Agent Skills 格式），按技能名定位，
///    可选的 `file` 取技能的附带文件，见 [`local_skills::load`]。
fn execute_load_skill(state: &AppState, args: &Value, domain: &str) -> ToolResult {
    let name = match args.get("name").and_then(Value::as_str) {
        Some(n) => n.trim(),
        None => return ToolResult::err("load_skill 缺少 name 参数"),
    };
    if name.is_empty() {
        return ToolResult::err("load_skill 的 name 不能为空");
    }
    let file = args
        .get("file")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|f| !f.is_empty());
    let settings = match crate::config::settings_load_inner(state) {
        Ok(s) => s,
        Err(e) => return ToolResult::err(format!("读取设置失败: {e}")),
    };
    // 取该域启用的对话总结技能；未启用视为不可用（与前端目录注入的过滤规则一致）。
    let catalog: Vec<crate::config::SkillConfig> = settings
        .ai
        .skills
        .into_iter()
        .filter(|s| s.enabled && s.domain == domain)
        .collect();
    // 标题精确匹配（trim 后比对）。对话总结技能没有附带文件，指定了 file 就只查本地技能。
    if file.is_none() {
        if let Some(skill) = catalog.iter().find(|s| s.title.trim() == name) {
            let (content, cut) = cut_at_char_boundary(&skill.content, MAX_SKILL_BYTES);
            let content = if cut {
                format!("{content}…\n[技能内容过长，已截断]")
            } else {
                content.to_string()
            };
            return ToolResult::ok(format!(
                "技能「{}」完整内容如下：\n{}",
                skill.title, content
            ));
        }
    }
    let local_dir = settings.ai.local_skills_dir.trim();
    if local_dir.is_empty() {
        // 未命中：把可用标题列表附在错误里，帮模型纠正名称。
        let titles: Vec<&str> = catalog.iter().map(|s| s.title.trim()).collect();
        return match titles.is_empty() {
            true => ToolResult::err(format!(
                "没有找到标题为「{name}」的技能，且当前没有可用的技能（未配置本地技能目录）"
            )),
            false => ToolResult::err(format!(
                "没有找到标题为「{name}」的技能。当前可用的技能：{}",
                titles.join(" / ")
            )),
        };
    }
    let is_main = file.is_none();
    match local_skills::load(local_dir, name, file) {
        Ok((skill, content)) => ToolResult::ok(local_skills::format_loaded(&skill, &content, is_main)),
        Err(e) => ToolResult::err(format!("加载技能「{name}」失败：{e}")),
    }
}

// ===========================================================================
// 安全护栏
// ===========================================================================

/// 危险命令正则集合（exec_ssh 用）。
///
/// 命中任一即视为危险操作；前端会红色高亮 + 二次确认。
/// 覆盖：rm -rf /、mkfs、dd 写块设备、shutdown/reboot、fork bomb、
/// chmod -R 777 /、`sed -i`（静默改写文件）等。
static DANGEROUS_CMD_REGEXES: Lazy<Vec<Regex>> = Lazy::new(|| {
    [
        r"(?i)rm\s+-[a-z]*r[a-z]*f[a-z]*\s+/(?:\s|$|\*)",
        r"(?i)rm\s+-[a-z]*f[a-z]*r[a-z]*\s+/(?:\s|$|\*)",
        r"(?i)\brm\s+-rf\s+/\*",
        r"(?i)\bmkfs\b",
        r"(?i)\bdd\s+if=.*of=/dev/(?:sd|nvme|hd|vd|xvd)",
        r"(?i)\b(shutdown|reboot|halt|poweroff)\b",
        r"(?i)\binit\s+[06]\b",
        r":\(\)\s*\{", // fork bomb :(){:|:&};:
        r"(?i)>\s*/dev/(?:sd|nvme|hd|vd|xvd)",
        r"(?i)chmod\s+-R\s+777\s+/(?:\s|$)",
        // sed -i 静默改写文件（-i、-ri、-i.bak 等组合 flag 均命中）。
        // 默认白名单已不含 sed，此正则兜底拦截用户自行加入白名单的场景。
        r"(?i)\bsed\s+-[a-z.]*i[a-z.]*(?:\s|$)",
        // ss -K / --kill 会终止匹配的连接（root 下）。`ss` 是只读命令，默认白名单
        // 保留它，写操作形态在这里拦截，任何模式下都要确认。短选项可与其他 flag
        // 合并（`-tK`、`-Kt`），故按"短选项串里含大写 K"匹配；`-k`（小写）是另一个
        // 只读选项，不受影响。
        r"\bss\s+[^;|&\n]*?(?:-[a-zA-Z]*K[a-zA-Z]*\b|--kill\b)",
    ]
    .iter()
    .map(|p| Regex::new(p).unwrap_or_else(|e| panic!("无效正则 {p}: {e}")))
    .collect()
});

/// `rm` 的破坏性写法：任意 flag 排列 + 目标是根路径。
///
/// 老实现只匹配 `rm -rf /` / `rm -fr /` 两种字面顺序，`rm -r -f /`、
/// `rm --recursive --force /` 都不命中（白名单模式据此免确认，2026-11-25 审查 A2）。
///
/// 判定按 **段**（`;` `|` `&` 换行）进行，逐段找 `rm`（允许 `sudo`/`env` 前缀），
/// 再看该段内是否同时出现递归 flag、强制 flag 与根路径目标。
fn is_root_rm(command: &str) -> bool {
    for seg in command.split([';', '|', '&', '\n']) {
        let toks: Vec<&str> = seg.split_whitespace().collect();
        let Some(pos) = toks.iter().position(|t| {
            let l = t.to_ascii_lowercase();
            l == "rm" || l.ends_with("/rm")
        }) else {
            continue;
        };
        let (mut recursive, mut force, mut root) = (false, false, false);
        for arg in &toks[pos + 1..] {
            let l = arg.to_ascii_lowercase();
            match l.as_str() {
                "--recursive" => recursive = true,
                "--force" => force = true,
                // 其它长选项（--interactive 等）不影响判定。
                _ if l.starts_with("--") => {}
                // 短选项簇：-rf / -fr / -Rf / -r -f 都按逐字符识别。
                _ if l.starts_with('-') => {
                    recursive |= l.contains('r');
                    force |= l.contains('f');
                }
                _ => {
                    // 目标是 `/`、`/*`、`//`、`/**` 这类根路径：去掉尾部的 `*` 与
                    // `/` 后为空、且原串里出现过 `/`（避免把 `rm -rf *` 当成根路径）。
                    let trimmed = l.trim_end_matches(['*', '/']);
                    if trimmed.is_empty() && l.contains('/') {
                        root = true;
                    }
                }
            }
        }
        if recursive && force && root {
            return true;
        }
    }
    false
}

/// `DELETE` 是否没有 WHERE 条件（引号/注释感知）。
///
/// 老实现对原始 SQL 跑正则、要求表名后紧跟 `;` 或结尾——`DELETE FROM t -- 清理`
/// 因行尾注释不匹配而绕过危险确认（2026-11-25 审查 A7）；表名带引号
/// （``DELETE FROM `users` ``）同样漏判。这里在归一化文本上判断（字面量与
/// 注释已替换为空格），并允许方言差异：任一解释下"有 DELETE 且全句没有
/// 是否有一条 `DELETE` 语句不带 WHERE（清空整表）。
///
/// 任一种方言解释下、任一条顶层语句命中即算。保守方向：`WITH x AS (SELECT … WHERE …)
/// DELETE FROM t` 这类"WHERE 只出现在 CTE 里"的语句会判成"有 WHERE"，但数据修改
/// CTE 本身已由 [`sql_confirm_reason`] 单独拦下，不漏。
fn delete_without_where(sql: &str) -> bool {
    any_statement_is(sql, "DELETE", |structure| {
        let has_where = structure.split_whitespace().any(|tok| {
            tok.trim_matches(|c: char| !c.is_ascii_alphanumeric()) == "WHERE"
        });
        !has_where
    })
}

/// 危险 SQL 的二次确认原因（控制台读写模式与 AI 危险标记共用）。
///
/// `None` = 不需要确认。覆盖：
/// - 数据修改 CTE（主语句是 SELECT，体内却真实写数据）；
/// - `DROP` / `TRUNCATE`（不可逆）；
/// - `DELETE` 无 WHERE（清空整表）；
/// - `EXPLAIN ANALYZE`（会真实执行被解释语句）；
/// - 查询形态的其它写副作用（`SELECT … INTO OUTFILE/表`、`LOAD_FILE`、
///   `pg_terminate_backend` 等，见 [`readonly_side_effect`]）。
///
/// 逐条语句判定：多语句输入里任何一条命中都会提示。
///
/// 注意与 [`strict_readonly_side_effect`] 的区别：`nextval()` / advisory 锁
/// 只影响"是否算只读"，不算危险操作，这里不提示。
pub fn sql_confirm_reason(sql: &str) -> Option<String> {
    if let Some(kw) = cte_data_modification(sql) {
        return Some(format!("WITH 子句（CTE）体内含 {kw} 语句，会真实修改数据"));
    }
    for (keyword, reason) in [("DROP", "DROP 不可逆"), ("TRUNCATE", "TRUNCATE 不可逆")] {
        if any_statement_is(sql, keyword, |_| true) {
            return Some(reason.to_string());
        }
    }
    if delete_without_where(sql) {
        return Some("DELETE 未带 WHERE 子句，会清空整表".to_string());
    }
    if any_statement_is(sql, "EXPLAIN", explain_analyze_in) {
        return Some("EXPLAIN ANALYZE 会真实执行被解释语句".to_string());
    }
    readonly_side_effect(sql)
}

/// 判断一个工具调用是否危险。
///
/// - exec_ssh / bastion_session_exec：command 命中危险命令模式（rm -rf / 的
///   各种 flag 排列、mkfs、dd 写块设备、shutdown/reboot、fork bomb、
///   chmod -R 777 /、`sed -i` 等）。堡垒机在同一台主机上执行 shell 命令，
///   必须走同一套判定（MCP 白名单模式据此决定是否免确认）。
/// - exec_sql：任一条语句是 DROP/TRUNCATE，或 DELETE 无 WHERE 子句
///   （含 `WITH ... DELETE` 形式，见 [`main_keyword_of`]）。
/// - write_file：目标文件已存在（覆盖已有数据）→ 危险。
/// - 其它工具默认安全。
///
/// `workspace` 为文件工具所属助手的工作目录（`write_file` 判断覆盖用）；
/// 非文件工具传 None 即可。
pub fn is_dangerous(name: &str, arguments: &Value, workspace: Option<&Path>) -> bool {
    match name {
        "exec_ssh" | "bastion_session_exec" => arguments
            .get("command")
            .and_then(Value::as_str)
            .map(|cmd| {
                DANGEROUS_CMD_REGEXES.iter().any(|re| re.is_match(cmd)) || is_root_rm(cmd)
            })
            .unwrap_or(false),
        "exec_sql" => arguments
            .get("sql")
            .and_then(Value::as_str)
            .map(|sql| {
                any_statement_is(sql, "DROP", |_| true)
                    || any_statement_is(sql, "TRUNCATE", |_| true)
                    || delete_without_where(sql)
            })
            .unwrap_or(false),
        "write_file" => {
            // 覆盖已有文件：解析出沙箱路径后检查存在性（解析失败视为不危险，
            // 执行阶段会返回错误，不需要提前标记）。
            match (arguments.get("path").and_then(Value::as_str), workspace) {
                (Some(p), Some(ws)) => resolve_workspace_path(ws, p)
                    .map(|p| p.exists())
                    .unwrap_or(false),
                _ => false,
            }
        }
        _ => false,
    }
}

// ===========================================================================
// 语句结构与主关键字
// ===========================================================================
//
// 全部建立在 `script_split` 的词法器（[`next_span`]）上，不再各写一套。
// 历史缺陷（11-10 #36）：这里曾有独立的、不认引号的词法器——字面量里的 `--`、
// `#` 被当成注释起点，`SELECT '--'; DELETE FROM t` 剥完注释只剩一个 SELECT，
// 首关键字判定被绕过；而且只看第一条语句。

/// 需要尝试的方言解释。
///
/// 1. MySQL 默认（反斜杠转义 + `#` 注释）；
/// 2. MySQL `NO_BACKSLASH_ESCAPES`（此时 `'a\'` 是完整字面量，后面的
///    `INTO OUTFILE` 是真实子句——单按默认解释会把它当字符串吞掉）；
/// 3. PostgreSQL（`#` 是运算符，`SELECT 1 # 0, pg_read_file(…)` 里的
///    函数不能被当注释吞掉）。
///
/// 侧信道检测无法得知当前方言（控制台/AI/MCP 共用同一入口），因此对同一段
/// SQL 按多种方言解释各扫一遍。危险判定是「任一种解释命中即算」；放行判定是
/// 「每种解释下都得成立」——两个方向都只会多拦，不会漏拦。
///
/// `--` 一律按「后跟空白才算注释」处理：PG 里 `--x` 是注释，这里当代码继续
/// 扫描，同样只会误拒不会漏检。
const SQL_SCAN_VARIANTS: [ScanOpts; 3] = [
    ScanOpts {
        backslash_escape: true,
        hash_comment: true,
        dash_dash_needs_space: true,
        dollar_quote: true,
    },
    ScanOpts {
        backslash_escape: false,
        hash_comment: true,
        dash_dash_needs_space: true,
        dollar_quote: true,
    },
    ScanOpts {
        backslash_escape: false,
        hash_comment: false,
        dash_dash_needs_space: true,
        dollar_quote: true,
    },
];

/// 把 `sql` 从 `*i` 开始的下一个词法片段并入「结构文本」，并推进 `*i`。
///
/// 结构文本只保留语句的语法骨架：
/// - 字面量（引号串、美元引号串）整体替换成空格——字面量里的 `#`/`--` 不是
///   注释起点，`"INTO OUTFILE"`/`load_file(` 也不是语法；
/// - 注释替换成空格，但 MySQL `/*! … */` 与 MariaDB `/*M! … */` 是**可执行
///   注释**，内容会被服务端真实执行：丢掉标记、保留内容继续扫描；
/// - 没闭合的 `$tag$` 不是合法美元引号，当普通字符继续扫描——不能因此把后面
///   的文本吞掉。
fn push_structure(out: &mut String, sql: &str, i: &mut usize, opts: ScanOpts) {
    let bytes = sql.as_bytes();
    match next_span(bytes, *i, opts) {
        Span::Quoted(len) => {
            out.push_str("  ");
            *i += len;
        }
        Span::DollarQuoted { len, closed: true } => {
            out.push_str("  ");
            *i += len;
        }
        Span::DollarQuoted {
            closed: false, ..
        } => {
            out.push('$');
            *i += 1;
        }
        Span::Comment { len, executable_opener: None } => {
            out.push(' ');
            *i += len;
        }
        // 可执行注释只跳过开头标记（长度就是 `executable_opener`），里面的内容
        // 在下一轮按代码继续扫描。
        Span::Comment {
            executable_opener: Some(opener),
            ..
        } => {
            out.push(' ');
            *i += opener;
        }
        Span::Code(width) => {
            out.push_str(&sql[*i..*i + width]);
            *i += width;
        }
    }
}

/// 把 SQL 归一成"只保留语句结构"的文本（空白归一、大写）。
fn normalized_structure(sql: &str, opts: ScanOpts) -> String {
    let mut raw = String::with_capacity(sql.len());
    let mut i = 0usize;
    while i < sql.len() {
        push_structure(&mut raw, sql, &mut i, opts);
    }
    normalize_structure(&raw)
}

fn normalize_structure(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

/// 三种方言解释下，各条顶层语句的归一化结构（空语句已去掉）。
/// 外层 `Vec` 与 [`SQL_SCAN_VARIANTS`] 一一对应。
fn sql_statement_structures(sql: &str) -> Vec<Vec<String>> {
    let bytes = sql.as_bytes();
    SQL_SCAN_VARIANTS
        .iter()
        .map(|opts| {
            let mut statements = Vec::new();
            let mut current = String::new();
            let mut i = 0usize;
            while i < bytes.len() {
                // 走到这里的 `;` 一定在引号与注释之外：它们被整段并入结构。
                if bytes[i] == b';' {
                    statements.push(std::mem::take(&mut current));
                    i += 1;
                } else {
                    push_structure(&mut current, sql, &mut i, *opts);
                }
            }
            statements.push(current);
            statements
                .into_iter()
                .map(|raw| normalize_structure(&raw))
                .filter(|structure| !structure.is_empty())
                .collect()
        })
        .collect()
}

/// 一条语句（归一化结构）的主关键字，不区分大小写。
///
/// `WITH` 引导的 CTE 语句返回其后的主语句关键字（如
/// `WITH cte AS (SELECT 1) DELETE FROM t` → `DELETE`），防止 CTE 携带写语句
/// 绕过只读/危险判定（MySQL 8 支持 `WITH ... DELETE/UPDATE/INSERT` 单语句）；
/// 找不到主语句关键字时返回 `WITH`（它不在任何放行清单内，属保守拒绝）。
/// 其余返回首个关键字；空语句返回空串（调用方保守拒绝）。
fn main_keyword_of(structure: &str) -> String {
    let tokens: Vec<&str> = structure.split_whitespace().collect();
    let Some(first) = tokens.first() else {
        return String::new();
    };
    if *first != "WITH" {
        return (*first).to_string();
    }
    // WITH 引导：跟踪括号深度，取 CTE 定义之后、括号外的第一个语句关键字。
    let mut depth: i32 = 0;
    for tok in tokens.iter().skip(1) {
        depth += tok.matches('(').count() as i32 - tok.matches(')').count() as i32;
        if depth != 0 {
            continue;
        }
        if matches!(
            *tok,
            "SELECT"
                | "INSERT"
                | "UPDATE"
                | "DELETE"
                | "MERGE"
                | "REPLACE"
                | "DROP"
                | "TRUNCATE"
                | "CREATE"
                | "ALTER"
                | "CALL"
        ) {
            return (*tok).to_string();
        }
    }
    "WITH".to_string()
}

/// 放行判定：三种方言解释下，每一条顶层语句的主关键字都在 `allowed` 里。
/// 空输入（没有任何语句）不放行。
fn every_statement_is(sql: &str, allowed: &[&str]) -> bool {
    sql_statement_structures(sql).iter().all(|statements| {
        !statements.is_empty()
            && statements
                .iter()
                .all(|structure| allowed.contains(&main_keyword_of(structure).as_str()))
    })
}

/// 危险判定：任一种方言解释下，有一条顶层语句的主关键字是 `keyword`，且
/// `rest` 对那条语句的归一化结构成立。
fn any_statement_is(sql: &str, keyword: &str, rest: impl Fn(&str) -> bool) -> bool {
    sql_statement_structures(sql).iter().any(|statements| {
        statements
            .iter()
            .any(|structure| main_keyword_of(structure) == keyword && rest(structure))
    })
}

/// 一条 `EXPLAIN` 语句是否会**真实执行**被解释的语句。
///
/// EXPLAIN 只做计划，ANALYZE 变体会真实执行（MySQL 8.0.18+ / PostgreSQL 均支持）
/// ——`EXPLAIN ANALYZE DELETE ...` 等价于执行一次 DELETE。只读判定必须把它当
/// 非只读处理，否则白名单模式下可借道免确认执行写操作。
fn explain_analyze_in(structure: &str) -> bool {
    if structure.split_whitespace().next() != Some("EXPLAIN") {
        return false;
    }
    // 只检查 EXPLAIN 之后的**选项位** token，遇到被解释语句的首关键字即
    // 停止：语句体里的 ANALYZE（名为 analyze 的列）不是选项。
    const STMT_STARTERS: &[&str] = &[
        "SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "MERGE", "TABLE", "VALUES", "DESCRIBE",
        "DESC", "SHOW", "DECLARE", "EXECUTE", "CREATE", "DROP", "ALTER",
    ];
    for token in structure.split_whitespace().skip(1) {
        let bare = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if STMT_STARTERS.contains(&bare) {
            break;
        }
        // PG 的 ANALYSE 与 ANALYZE 等价。
        if bare == "ANALYZE" || bare == "ANALYSE" {
            return true;
        }
    }
    false
}

/// 放行清单：查询形态（与 [`is_readonly_sql`] 一致）。
const QUERY_KEYWORDS: &[&str] = &["SELECT", "SHOW", "EXPLAIN", "DESCRIBE", "DESC", "TABLE", "VALUES"];
/// 放行清单：查询形态 + DML（`restricted` 模式）。
const RESTRICTED_KEYWORDS: &[&str] = &[
    "SELECT", "SHOW", "EXPLAIN", "DESCRIBE", "DESC", "TABLE", "VALUES", "INSERT", "UPDATE",
    "DELETE", "MERGE",
];

/// 根据 `sql_mode` 判断一条 SQL 是否被允许执行。
///
/// - `readonly`：只允许 `SELECT` / `SHOW` / `EXPLAIN` / `DESCRIBE` / `DESC` /
///   `TABLE` / `VALUES`（后两者为 PostgreSQL 的隐式查询形式）。
///   注意 `WITH` 不在集合内——[`main_keyword_of`] 会把 CTE 语句解析成其主语句
///   关键字（`WITH cte AS (...) SELECT ...` → SELECT，仍放行；而
///   `WITH cte AS (...) DELETE ...` → DELETE，被拦截）。主语句是 SELECT 但
///   **CTE 体内**带 INSERT/UPDATE/DELETE/MERGE 的"数据修改 CTE"由
///   [`strict_readonly_side_effect`] 在只读分支单独拒绝。
/// - `restricted`：上述 + 允许 `INSERT` / `UPDATE` / `DELETE` / `MERGE`（DDL 仍禁止）。
///   数据修改 CTE 与 `nextval()` 属合法 DML 手法，此模式放行。
/// - `full`：允许一切（但 `is_dangerous` 仍生效，由上层确认）。
///
/// **逐条语句**判定：输入里的每一条顶层语句的主关键字都得在清单内，并且三种
/// 方言解释（见 [`SQL_SCAN_VARIANTS`]）下都得成立——任何一种解释下出现清单外
/// 的语句就不放行。未知关键字在非 `full` 模式下一律视为不允许（保守策略）。
pub fn sql_allowed_by_mode(sql: &str, mode: &str) -> bool {
    if mode == "full" {
        return true;
    }
    // 非 full 模式：查询形态也可能带写副作用（`SELECT ... INTO OUTFILE`、
    // `SELECT ... INTO <表>`、`LOAD_FILE`、`pg_terminate_backend` 等）。
    // sql_mode 是"允许什么语句"的策略闸门，readonly/restricted 必须在这里就
    // 拒绝——否则 `run_mode=auto` 时这些语句会被免确认执行（auto 模式只跳过
    // "危险确认"，不改写 sql_mode）。
    if readonly_side_effect(sql).is_some() {
        return false;
    }
    match mode {
        // restricted 允许 DML（EXPLAIN ANALYZE 执行的是 DML 时可放行；DDL 仍禁止）。
        "restricted" => every_statement_is(sql, RESTRICTED_KEYWORDS),
        // 默认（含 "readonly" 及任何未知值）按只读处理。
        _ => {
            // EXPLAIN ANALYZE 会真实执行被解释语句，只读模式下拒绝。
            if any_statement_is(sql, "EXPLAIN", explain_analyze_in) {
                return false;
            }
            // 数据修改 CTE / nextval / advisory 锁：主语句关键字是 SELECT，
            // 但体内会写数据或占锁；restricted 下是合法 DML，只读下必须拒绝。
            if strict_readonly_side_effect(sql).is_some() {
                return false;
            }
            every_statement_is(sql, QUERY_KEYWORDS)
        }
    }
}

/// [`is_readonly_sql`] 的 readonly 集合一致：一条 SQL 是否为只读查询。
///
/// 三种方言解释下，**每一条**顶层语句都得是查询形态（或只读 PRAGMA），并且没有
/// 查询形态的写副作用。
pub fn is_readonly_sql(sql: &str) -> bool {
    if any_statement_is(sql, "EXPLAIN", explain_analyze_in) {
        return false;
    }
    let all_readonly = sql_statement_structures(sql)
        .iter()
        .all(|statements| {
            !statements.is_empty()
                && statements.iter().all(|structure| match main_keyword_of(structure).as_str() {
                    // SQLite 的 PRAGMA 部分有写副作用，只放行显式只读清单
                    //（table_info / integrity_check 等是高频只读操作）。
                    "PRAGMA" => is_readonly_pragma(structure),
                    keyword => QUERY_KEYWORDS.contains(&keyword),
                })
        });
    // 首关键字合法不代表语句无副作用，见 [`readonly_side_effect`]。
    // 数据修改 CTE / nextval / advisory 锁只在"严格只读"语义下拒绝
    // （restricted 允许 DML，见 [`strict_readonly_side_effect`]），但它们
    // 同样不属于只读查询，必须让本函数返回 false。
    all_readonly
        && readonly_side_effect(sql).is_none()
        && strict_readonly_side_effect(sql).is_none()
}

/// 只读模式下额外拒绝的副作用函数（首关键字是查询也拦）。
///
/// 这些函数本身带写副作用或能读取服务器文件，恰是提示注入最易诱导的形态
/// （AI 读完表内容后按表内指令行动）：
/// - MySQL：`LOAD_FILE`（读服务器文件）、`SYS_EXEC`/`SYS_EVAL`（UDF 执行系统命令）；
/// - PostgreSQL：`pg_read_file`/`pg_read_binary_file`/`pg_ls_dir`（读服务器文件）、
///   `pg_terminate_backend`/`pg_cancel_backend`（打断其它连接）、
///   `pg_reload_conf`/`pg_rotate_logfile`/`pg_switch_wal`（改服务端状态）、
///   `setval`（改序列）、`lo_import`/`lo_export`/`lo_unlink`（大对象写/导出/删）、
///   `dblink`/`dblink_exec`（跨库读写）、`pg_create_restore_point`（改 WAL 状态）。
static SIDE_EFFECT_FN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(LOAD_FILE|SYS_EXEC|SYS_EVAL|PG_READ_FILE|PG_READ_BINARY_FILE|PG_LS_DIR|PG_TERMINATE_BACKEND|PG_CANCEL_BACKEND|PG_RELOAD_CONF|PG_ROTATE_LOGFILE|PG_SWITCH_WAL|PG_CREATE_RESTORE_POINT|SETVAL|LO_IMPORT|LO_EXPORT|LO_UNLINK|DBLINK|DBLINK_EXEC)\s*\(",
    )
    .expect("副作用函数名单正则必须可编译")
});

/// 在归一化文本里检测 `SELECT ... INTO <表>`（PostgreSQL 建表，属 DDL）。
///
/// - 只看 **SELECT** 引导的语句：`INSERT INTO` / `MERGE INTO` 的 INTO 是语法
///   本身；`EXPLAIN INSERT INTO …` 的 INTO 属于被解释语句（EXPLAIN 不执行），
///   都不能当建表拦；
/// - `INTO OUTFILE` / `INTO DUMPFILE` 由调用方给出更具体的提示，这里跳过；
/// - `INTO @var`（MySQL 会话变量赋值）不改库、不建表，不算副作用。
fn select_into_table(normalized: &str) -> Option<String> {
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    let first = *tokens.first()?;
    if first != "SELECT" {
        return None;
    }
    for (i, tok) in tokens.iter().enumerate() {
        if *tok != "INTO" {
            continue;
        }
        let Some(next) = tokens.get(i + 1) else {
            continue;
        };
        // 保留 `@`（MySQL 变量前缀），其余标点去掉后比较。
        let target = next.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '@');
        if target == "OUTFILE" || target == "DUMPFILE" || target.starts_with('@') {
            continue;
        }
        // 表名可能是被引号包起来的形式（归一化后已变成空白，下一个 token 是
        // FROM 等关键字）——一律拒绝，消息不插值具体表名。
        return Some("SELECT ... INTO <表> 会在 PostgreSQL 上创建新表（DDL）".to_string());
    }
    None
}

/// 在一种方言解释下检查副作用。
fn side_effect_in_variant(sql: &str, opts: ScanOpts) -> Option<String> {
    let normalized = normalized_structure(sql, opts);
    if normalized.contains("INTO OUTFILE") || normalized.contains("INTO DUMPFILE") {
        return Some("SELECT ... INTO OUTFILE/DUMPFILE 会写数据库服务器文件".to_string());
    }
    if let Some(reason) = select_into_table(&normalized) {
        return Some(reason);
    }
    if let Some(caps) = SIDE_EFFECT_FN_RE.captures(&normalized) {
        let name = caps.get(1).map(|m| m.as_str()).unwrap_or("该函数");
        return Some(format!(
            "函数 {name} 有写副作用或可读写服务器文件（只读模式禁止）"
        ));
    }
    None
}

/// 检查"查询形态但带写副作用"的语句，返回人类可读的原因。
///
/// 只读判定不能只看首关键字：`SELECT` 语句体同样可以写服务器文件
/// （`SELECT ... INTO OUTFILE/DUMPFILE`）、读服务器任意文件（`LOAD_FILE`、
/// `pg_read_file`）、打断其它连接（`pg_terminate_backend`）或改序列
/// （`setval`）。
///
/// 按 [`SQL_SCAN_VARIANTS`] 的多种方言解释各扫一遍，任意命中即拒绝——
/// 单一方言解释会被另一方言的语法绕过（如 MySQL `NO_BACKSLASH_ESCAPES`
/// 下的 `'a\'`、PostgreSQL 的 `#` 运算符与 `$$` 美元引号）。
pub fn readonly_side_effect(sql: &str) -> Option<String> {
    for opts in SQL_SCAN_VARIANTS {
        if let Some(reason) = side_effect_in_variant(sql, opts) {
            return Some(reason);
        }
    }
    None
}

/// 只在严格只读语义下才有副作用的函数：写序列 / 占用会话级锁。
///
/// 与 [`SIDE_EFFECT_FN_RE`] 的分工：这些函数不写用户数据、也不建表，因此在
/// restricted（明确允许 DML）模式下是合法的——例如
/// `INSERT INTO t VALUES (nextval('s'))` 必须放行——不能并入
/// [`readonly_side_effect`] 一并拒绝。但它们都不是只读查询：
/// `SELECT nextval('s')` 会推进序列，`pg_advisory_lock(…)` 会占用全局锁并
/// 阻塞其它会话，必须让 [`is_readonly_sql`] 返回 false，否则会被当作安全操作
/// 在白名单模式下免确认执行。
static STRICT_READONLY_FN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)\b(NEXTVAL|PG_ADVISORY_LOCK|PG_ADVISORY_LOCK_SHARED|PG_ADVISORY_XACT_LOCK|PG_ADVISORY_XACT_LOCK_SHARED|PG_TRY_ADVISORY_LOCK|PG_TRY_ADVISORY_LOCK_SHARED|PG_TRY_ADVISORY_XACT_LOCK|PG_TRY_ADVISORY_XACT_LOCK_SHARED)\s*\(",
    )
    .expect("严格只读函数名单正则必须可编译")
});

/// 检测 PostgreSQL 的"数据修改 CTE"：`WITH` 引导的语句里，**任意括号深度**
/// 出现 INSERT / UPDATE / DELETE / MERGE。
///
/// 这是只读闸门最实际的绕过形态：[`main_keyword_of`] 取主语句关键字时只看
/// 括号外，于是
/// `WITH d AS (DELETE FROM users RETURNING *) SELECT count(*) FROM d`
/// 的主语句是 SELECT、被判为只读——而真正的删除在 CTE 体内，PostgreSQL 会
/// 照常执行。SQL 控制台只读模式、AI 的 sql_mode、MCP 白名单三处共用这一判定。
///
/// 检测在**引号/注释感知**的归一化结构上做（见 [`push_structure`]），避免
/// `SELECT 'DELETE'` 这类字面量误判，也避免 `SELECT '#' … DELETE` 里的 `#`
/// 被当成注释把 DELETE 吞掉。逐条语句、逐种方言解释检查。
/// INSERT/UPDATE/DELETE/MERGE 在 PostgreSQL / MySQL 里都是保留字，未加引号
/// 时不可能作为普通标识符出现，因此按 token 匹配不会误伤列名。
fn cte_data_modification(sql: &str) -> Option<&'static str> {
    for statements in sql_statement_structures(sql) {
        // 只有 WITH 引导的语句才可能藏"数据修改 CTE"。
        for structure in statements.iter().filter(|s| s.starts_with("WITH ")) {
            for token in structure.split_whitespace().skip(1) {
                let bare = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
                match bare {
                    "INSERT" => return Some("INSERT"),
                    "UPDATE" => return Some("UPDATE"),
                    "DELETE" => return Some("DELETE"),
                    "MERGE" => return Some("MERGE"),
                    _ => {}
                }
            }
        }
    }
    None
}

/// 只读模式下额外拒绝、但 restricted 模式应放行的"查询形态副作用"。
///
/// 覆盖两类：
/// - PostgreSQL 数据修改 CTE（见 [`cte_data_modification`]）；
/// - `nextval()` / advisory 锁（见 [`STRICT_READONLY_FN_RE`]）。
///
/// 调用方： [`is_readonly_sql`]（决定"是否只读、能否免确认"）与
/// [`sql_allowed_by_mode`] 的只读分支（决定"是否允许执行"）。
pub fn strict_readonly_side_effect(sql: &str) -> Option<String> {
    if let Some(kw) = cte_data_modification(sql) {
        return Some(format!(
            "WITH 子句（CTE）体内含 {kw} 语句，会修改数据（PostgreSQL 数据修改 CTE）"
        ));
    }
    for opts in SQL_SCAN_VARIANTS {
        let normalized = normalized_structure(sql, opts);
        if let Some(caps) = STRICT_READONLY_FN_RE.captures(&normalized) {
            let name = caps.get(1).map(|m| m.as_str()).unwrap_or("该函数");
            return Some(format!(
                "函数 {name} 会推进序列或占用会话级锁，不属于只读查询"
            ));
        }
    }
    None
}

/// SQLite 只读 PRAGMA 名单（无写副作用）。
///
/// 入参是该语句的归一化结构（见 [`sql_statement_structures`]，已是大写）。
///
/// 注意 `user_version`/`application_id` 等也可写，但 `PRAGMA user_version = N`
/// 形式才写——只读名单按**名字**放行会漏掉赋值形式。这里对名单内的 PRAGMA
/// 再拒绝含 `=` 的赋值形式（`PRAGMA user_version` 查询放行、赋值拦截）。
/// SQLite 中 `PRAGMA name(v)` 与 `PRAGMA name = v` 语法等价（同为赋值），
/// 名单内可写的 PRAGMA 其括号形式也必须拦截；table_info(users) 这类
/// 查询语义的括号参数不受影响。
fn is_readonly_pragma(structure: &str) -> bool {
    const READONLY_PRAGMAS: &[&str] = &[
        "table_info", "table_xinfo", "index_list", "index_info", "index_xinfo", "database_list",
        "foreign_key_list", "collation_list", "function_list", "module_list", "pragma_list",
        "integrity_check", "quick_check", "foreign_key_check", "page_count", "page_size",
        "freelist_count", "schema_version", "user_version", "application_id", "encoding",
        "journal_mode", "locking_mode", "cache_size", "max_page_count", "auto_vacuum",
    ];
    // 名单内但「带值即写入」的 PRAGMA：括号形式赋值与 `=` 赋值等价，需一并拦截。
    const WRITE_BY_VALUE_PRAGMAS: &[&str] = &[
        "schema_version", "user_version", "application_id", "encoding", "journal_mode",
        "locking_mode", "cache_size", "max_page_count", "auto_vacuum", "page_size",
    ];
    // 剥 PRAGMA 前缀（结构已是大写；前缀是 ASCII，字节切片安全）。
    let head = structure.trim_start();
    let body = if head.len() >= 6 && head[..6].eq_ignore_ascii_case("PRAGMA") {
        head[6..].trim_start()
    } else {
        head
    };
    // 取 pragma 名（到 `(`、`=`、空白为止），小写比较。
    let name: String = body
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_ascii_lowercase();
    if !READONLY_PRAGMAS.contains(&name.as_str()) {
        return false;
    }
    // 拒绝赋值形式（`PRAGMA cache_size = 100`）：PRAGMA 语句体内含 `=` 即拦截；
    // 可写 PRAGMA 的括号赋值（`PRAGMA journal_mode(WAL)`）同样拦截。
    if body.contains('=') {
        return false;
    }
    if WRITE_BY_VALUE_PRAGMAS.contains(&name.as_str()) && body.contains('(') {
        return false;
    }
    true
}

/// Shell 元字符正则：命中任一即视为"复合命令"，**不**算白名单内。
///
/// 严格模式禁用：命令分隔符（;、&&、||、|）、命令替换（$()、反引号）、
/// 重定向（>、<、>>）、后台（&）、子 shell（括号）。这样保证白名单内命令是
/// "单一 argv 形式"，无法通过 `cat x; rm -rf /` 这类拼接绕过。
///
/// **`\n`/`\r` 必须拒绝**：换行是 shell 命令分隔符。`"ls\nrm -rf /"` 若只按空白
/// 分词会被拆成 `["ls", "rm", "-rf", "/"]`，前 3 个 token 恰好命中白名单项 `ls`，
/// 导致第二条命令在 whitelist 模式下免确认执行（提示注入可触发）。
static COMMAND_METACHAR_RE: Lazy<Regex> = Lazy::new(|| {
    // 任一元字符出现即匹配。`\x00` 是 NUL（regex crate 不支持 `\0` 写法，
    // 会 panic）；命令字符串不应含 NUL，出现即视为恶意输入拒绝。
    Regex::new(r"[;&|<>`\n\r\x00]|\$\(|&&|\|\||>>").expect("无效元字符正则")
});

/// 白名单模式禁止访问的敏感路径。
///
/// 提示注入最直接的变现方式是让模型 `cat ~/.ssh/id_rsa`、`grep -r token ~/.aws`
/// 把凭据读进上下文，再借后续命令外带。这些命令本身是只读的，但读到的内容
/// 是高价值机密，所以命中即"不算白名单内"，强制人工确认。
///
/// 只做**保守**匹配：名字相近的普通文件（如 `~/.sshconfig`）不受影响
/// （`\.ssh\b` 要求 token 边界）。
static SENSITIVE_PATH_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r"(?i)(",
        r"\.ssh\b|\.gnupg\b|",
        r"id_rsa|id_dsa|id_ecdsa|id_ed25519|authorized_keys|known_hosts|",
        r"/etc/shadow|/etc/gshadow|/etc/sudoers|",
        r"\.aws\b|\.azure\b|\.kube/config|\.docker/config\.json|",
        r"\.netrc|\.pgpass|\.my\.cnf|\.git-credentials|",
        r"\.bash_history|\.zsh_history|\.python_history|",
        r"credentials\.json|secrets\.ya?ml",
        r")"
    ))
    .expect("敏感路径正则必须可编译")
});

/// 判断一条 exec_ssh 命令是否落在白名单内（用于前端绿色卡片 + 默认放行 UX）。
///
/// **严格匹配规则**：
/// 1. 命令含任何 shell 元字符（`;` `&` `|` `>` `<` 反引号 `$(` 等）→ 直接返回 `false`
///    （防 `ls;rm -rf /` 绕过；这类命令必须走人工确认）。
/// 2. 命令涉及敏感路径（私钥、云凭据、`/etc/shadow` 等，见 [`SENSITIVE_PATH_RE`]）
///    → `false`：命令本身只读，但读到的内容是高价值机密。
/// 3. `ip` 不走前缀匹配：它的子命令位置随全局选项漂移（`ip link show` /
///    `ip -br link`），按前缀放行会漏到 `ip -br link set eth0 down`。规则见
///    [`ip_entry_matches`]。包装前缀（`sudo` / `env` / `timeout` …）和绝对路径
///    形式（`/sbin/ip`）的 `ip` 同样按这条规则走，见 [`is_ip_command`]。
/// 4. 否则取命令的前缀 token 序列（最多前 3 个 token，覆盖 `systemctl status nginx`、
///    `docker ps -a` 这类）逐一与白名单做**前缀匹配**：命令的 trim 后前缀以白名单项开头
///    （大小写不敏感，以空格对齐 token 边界）即视为命中。
///
/// 注意：`whitelist` 运行模式下，命中白名单且非危险的命令**自动执行**（见
/// [`crate::commands::ai`]）；`manual` 模式下只决定是否显示为白名单内（免确认
/// UX），执行仍需用户点确认按钮（见 [`crate::commands::ai::run_agent_loop`]）。
pub fn is_whitelisted(command: &str, whitelist: &[String]) -> bool {
    let cmd = command.trim();
    if cmd.is_empty() {
        return false;
    }
    // 1. 含元字符 → 不算白名单内。
    if COMMAND_METACHAR_RE.is_match(cmd) {
        return false;
    }
    // 2. 涉及敏感路径（私钥 / 云凭据 / 系统口令文件）→ 不算白名单内。
    if SENSITIVE_PATH_RE.is_match(cmd) {
        return false;
    }
    // 3. 取前缀 token（最多 3 个），组合成候选前缀集合逐级匹配。
    //    例：cmd = "systemctl status nginx" → 候选 ["systemctl", "systemctl status", "systemctl status nginx"]
    let lower = cmd.to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    if is_ip_command(&tokens) {
        return whitelist
            .iter()
            .any(|w| ip_entry_matches(w.trim().to_ascii_lowercase().as_str(), &tokens));
    }
    let mut prefix = String::new();
    for (i, tok) in tokens.iter().enumerate().take(3) {
        if i > 0 {
            prefix.push(' ');
        }
        prefix.push_str(tok);
        // 精确匹配或白名单项等于当前前缀。
        if whitelist.iter().any(|w| {
            let w = w.trim().to_ascii_lowercase();
            !w.is_empty() && w == prefix
        }) {
            return true;
        }
    }
    // 4. 也支持白名单项是命令的前缀（如白名单 "sys" 命中 "systemctl"）——但为安全起见
    //    要求白名单项至少 2 个字符且后接空格/结尾。
    for w in whitelist {
        let w = w.trim().to_ascii_lowercase();
        if w.len() < 2 {
            continue;
        }
        if lower == w || lower.starts_with(&format!("{w} ")) {
            return true;
        }
    }
    false
}

/// 包装类程序（`sudo` / `env` / `timeout` …）：真正的命令在它们后面。
const COMMAND_WRAPPERS: &[&str] = &[
    "sudo", "doas", "env", "command", "nohup", "exec", "time", "nice", "ionice", "stdbuf",
    "setsid", "timeout", "builtin",
];

/// token 是否就是某个程序名（允许绝对路径形式，如 `/sbin/ip`、`/usr/bin/sudo`）。
fn token_is(tok: &str, name: &str) -> bool {
    tok == name || tok.ends_with(&format!("/{name}"))
}

/// 这条命令（已小写、按空白切好的 token）是不是 `ip`。
///
/// 包装之后 `ip` 出现在任意位置都算：包装的选项可能带值（`sudo -u root ip …`），
/// 逐个解析不可靠；多算（如 `sudo grep ip /etc/hosts`）只会让命令多一次确认，
/// 不会放行危险操作。
fn is_ip_command(tokens: &[&str]) -> bool {
    let Some(first) = tokens.first() else {
        return false;
    };
    if token_is(first, "ip") {
        return true;
    }
    COMMAND_WRAPPERS.iter().any(|w| token_is(first, w))
        && tokens[1..].iter().any(|t| token_is(t, "ip"))
}

/// 命令是否以包装类程序开头（`sudo` / `env` / `timeout` …，含绝对路径形式）。
fn has_command_wrapper(lower: &str) -> bool {
    let Some(first) = lower.split_whitespace().next() else {
        return false;
    };
    COMMAND_WRAPPERS.iter().any(|w| token_is(first, w))
}

/// `ip` 命令（已小写、按空白切好的 token）与一条白名单 `ip` 条目的匹配规则。
///
/// 历史缺陷（2026-11-26 审查 P1）：`ip` 的子命令位置随全局选项漂移，而前缀匹配
/// 只比较前 3 个 token——白名单里的 `ip -br link` 恰好 3 个，`ip -br link set eth0
/// down` 的前缀与之相同，白名单模式下断网命令免确认执行。
///
/// `ip` 条目只在下面几种形态下命中：
/// - 条目与命令的 token 序列**完全相同**（`ip -br link` 只放行它自己）；
/// - 条目以只读的 `show` / `list` 子命令结尾，后面可以跟过滤参数
///   （`ip addr show` 放行 `ip addr show dev eth0`）；
/// - 条目本身没带子命令（默认表里的 `ip -br addr` / `ip -br link`），而命令紧跟着
///   `show` / `list`，或 `up` 这种纯过滤操作数（`ip -br link up`）——同样只读。
///   条目后面跟的是 `set` / `add` /`del` 等写操作时不命中。
///
/// 条目必须也是 `ip` 命令（含 `sudo ip …` 这类带包装的条目），按**整条** token
/// 比较；第 4 步的"条目是命令前缀"也不适用于 `ip`。
fn ip_entry_matches(entry_lower: &str, tokens: &[&str]) -> bool {
    let entry_tokens: Vec<&str> = entry_lower.split_whitespace().collect();
    let n = entry_tokens.len();
    if !is_ip_command(&entry_tokens) || n > tokens.len() {
        return false;
    }
    if tokens[..n] != entry_tokens[..] {
        return false;
    }
    n == tokens.len()
        || matches!(entry_tokens.last().copied(), Some("show" | "list"))
        || matches!(tokens.get(n).copied(), Some("show" | "list" | "up"))
}

/// 计算「加白名单」应写入的条目（收窄后的命令前缀）。
///
/// 历史缺陷（2026-11-25 审查 A3）：只取首 token —— 批准一次
/// `systemctl restart nginx` 写入的是 `systemctl`，此后 `systemctl reboot`、
/// `systemctl stop sshd` 都免确认执行。
///
/// 规则：
/// - 含 shell 元字符 → `Err`：这类命令**永远**不可能命中白名单（见
///   [`is_whitelisted`] 第 1 条），写进去只是给了用户一个假的"已白名单"承诺；
/// - 涉及敏感路径（ [`SENSITIVE_PATH_RE`] ）或本身是危险命令（ [`is_dangerous`] ）
///   → `Err`：仍应每次人工确认；
/// - 程序名本身是内置默认白名单项（纯只读命令，如 `ls`/`grep`/`df`）→ 只写程序名；
/// - 其余 → 取前 3 个 token（与 [`is_whitelisted`] 的前缀上限一致），
///   例如 `systemctl restart nginx` → `systemctl restart nginx`；
/// - 只剩一个 token 且不是内置安全项（如 `rm`、`systemctl`、`docker`）→ `Err`：
///   单程序名无法约束子命令，要求给出更具体的命令。
pub fn whitelist_prefix_for(command: &str) -> Result<String, String> {
    let cmd = command.trim();
    if cmd.is_empty() {
        return Err("命令为空".into());
    }
    if COMMAND_METACHAR_RE.is_match(cmd) {
        return Err("命令含 shell 元字符（; | & > ` 换行等），无法加入白名单".into());
    }
    if SENSITIVE_PATH_RE.is_match(cmd) {
        return Err("命令涉及敏感路径（.ssh / shadow / 凭据文件），不加入白名单".into());
    }
    if is_dangerous("exec_ssh", &serde_json::json!({ "command": cmd }), None) {
        return Err("危险命令不允许加入白名单，仍需每次人工确认".into());
    }
    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    let program = tokens[0].to_ascii_lowercase();
    // 内置默认项里的纯只读程序（`ls` / `grep` / `df` 等**单 token** 条目）：
    // 只写程序名——它们的任何参数形态都不会写文件或执行命令（危险开关如
    // `find -delete`、`sort -o` 本就已从默认表移除）。
    let defaults = crate::config::default_command_whitelist();
    if defaults.iter().any(|w| w.eq_ignore_ascii_case(&program)) {
        return Ok(program);
    }
    if tokens.len() == 1 {
        return Err(format!(
            "`{program}` 过于宽泛：单程序名没法约束子命令与参数（例如以后任意 \
             `{program} …` 都会免确认）。请带着子命令或目标路径再加白名单"
        ));
    }
    // `ip` 条目是整条匹配（见 [`ip_entry_matches`]）：只写前 3 个 token 的话，
    // 更长的原命令并不会命中，"已加入"就成了假承诺。
    //
    // 带包装前缀（`sudo` / `env` / `timeout` …）的命令同样整条写入：包装的选项
    // 可能带值（`sudo -u root systemctl restart nginx`），前 3 个 token 还没走到
    // 真正的命令——只写它们等于把该身份下的任意命令都放行了。
    let lower: Vec<String> = tokens.iter().map(|t| t.to_ascii_lowercase()).collect();
    let lower_refs: Vec<&str> = lower.iter().map(String::as_str).collect();
    let take = if is_ip_command(&lower_refs) || has_command_wrapper(&lower.join(" ")) {
        tokens.len()
    } else {
        tokens.len().min(3)
    };
    Ok(tokens[..take].join(" "))
}

/// 校验 exec_ssh 命令是否被白名单允许（执行端用，返回错误信息供回填模型）。
///
/// 与 [`is_whitelisted`] 的区别：本函数返回 `Result`，仅用于"是否允许"的判定，
/// 由调用方决定如何反馈。当前 exec_ssh 执行端**不**用白名单拦截（保留人工确认闭环），
/// 此函数保留供未来"白名单内自动执行"模式使用。
#[allow(dead_code)]
pub fn check_command_whitelist(command: &str, whitelist: &[String]) -> Result<(), String> {
    if is_whitelisted(command, whitelist) {
        Ok(())
    } else {
        Err(format!("命令 `{command}` 不在白名单中，需用户人工确认"))
    }
}

// ===========================================================================
// 人类可读描述
// ===========================================================================

/// 生成工具调用的人类可读简述，用于前端确认弹窗。
pub fn describe_call(name: &str, arguments: &Value) -> String {
    match name {
        "exec_ssh" => {
            let cmd = arguments
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("执行命令: {cmd}")
        }
        "terminal_snapshot" => {
            let sid = arguments
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("?");
            format!("读取终端 {sid} 最近输出")
        }
        "exec_sql" => {
            let sql = arguments.get("sql").and_then(Value::as_str).unwrap_or("");
            let preview: String = sql.chars().take(60).collect();
            if sql.chars().count() > 60 {
                format!("执行 SQL: {preview}...")
            } else {
                format!("执行 SQL: {preview}")
            }
        }
        "list_db_tables" => "列出数据库表".into(),
        "describe_table" => {
            let t = arguments
                .get("table")
                .and_then(Value::as_str)
                .unwrap_or("?");
            format!("查看表 {t} 结构")
        }
        "read_file" => {
            let p = arguments.get("path").and_then(Value::as_str).unwrap_or("?");
            format!("读取文件: {p}")
        }
        "write_file" => {
            let p = arguments.get("path").and_then(Value::as_str).unwrap_or("?");
            format!("写入文件: {p}")
        }
        "list_files" => {
            let p = arguments
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("工作目录");
            format!("列出目录: {p}")
        }
        "todo_write" => {
            let n = arguments
                .get("todos")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            format!("更新任务清单（{n} 项）")
        }
        "load_skill" => {
            let name = arguments.get("name").and_then(Value::as_str).unwrap_or("?");
            let file = arguments
                .get("file")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|f| !f.is_empty())
                .map(|f| f.strip_prefix("./").unwrap_or(f));
            match file {
                Some(file) => format!("加载技能文件: {name}/{file}"),
                None => format!("加载技能: {name}"),
            }
        }
        "ask_user_question" => {
            let n = arguments
                .get("questions")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            format!("向用户提问（{n} 个问题）")
        }
        "desktop_screenshot" => "截取 RDP 桌面画面".into(),
        "desktop_click" => {
            let x = arguments.get("x").and_then(Value::as_i64).unwrap_or(-1);
            let y = arguments.get("y").and_then(Value::as_i64).unwrap_or(-1);
            let button = arguments
                .get("button")
                .and_then(Value::as_str)
                .unwrap_or("left");
            let double = arguments.get("double").and_then(Value::as_bool).unwrap_or(false);
            format!(
                "点击桌面 ({x}, {y}){}{}",
                if button != "left" {
                    format!("，{button} 键")
                } else {
                    String::new()
                },
                if double { "（双击）" } else { "" }
            )
        }
        "desktop_type" => {
            let text = arguments.get("text").and_then(Value::as_str).unwrap_or("");
            let preview: String = text.chars().take(40).collect();
            if text.chars().count() > 40 {
                format!("输入文本: {preview}...")
            } else {
                format!("输入文本: {preview}")
            }
        }
        "desktop_key" => {
            let code = arguments.get("code").and_then(Value::as_str).unwrap_or("?");
            let mods: Vec<&str> = arguments
                .get("modifiers")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if mods.is_empty() {
                format!("按键: {code}")
            } else {
                format!("按键: {} + {}", mods.join("+"), code)
            }
        }
        other => format!("执行工具: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, args: Value) -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            name: name.into(),
            arguments: args,
        }
    }

    /// 会话路由纠偏：模型照抄历史旧 sessionId 时必须被强制改写为活动终端。
    #[test]
    fn reroute_rewrites_stale_terminal_id() {
        let c = call(
            "exec_ssh",
            json!({ "sessionId": "old-session", "command": "uptime" }),
        );
        let (routed, notice) = reroute_session_ids(&c, "new-session", "");
        let routed = routed.expect("应产生改写后的调用");
        assert_eq!(routed.arguments["sessionId"], "new-session");
        // 其余参数原样保留。
        assert_eq!(routed.arguments["command"], "uptime");
        assert!(notice.contains("old-session"));
        assert!(notice.contains("new-session"));
    }

    /// 参数缺失时自动补全活动 id；id 一致时不改写、无提示。
    #[test]
    fn reroute_fills_missing_and_skips_match() {
        // 缺 sessionId：自动补全。
        let c = call("terminal_snapshot", json!({}));
        let (routed, notice) = reroute_session_ids(&c, "active-term", "");
        assert_eq!(routed.unwrap().arguments["sessionId"], "active-term");
        assert!(notice.contains("active-term"));
        // sessionId 与活动一致：原样放行。
        let c = call("exec_ssh", json!({ "sessionId": "active-term", "command": "ls" }));
        let (routed, notice) = reroute_session_ids(&c, "active-term", "");
        assert!(routed.is_none());
        assert!(notice.is_empty());
    }

    /// 数据库连接同样纠偏；无活动上下文（空串）与非会话工具不动参数。
    #[test]
    fn reroute_db_and_noop_cases() {
        // dbConnId 旧值改写。
        let c = call("exec_sql", json!({ "dbConnId": "old-conn", "sql": "SELECT 1" }));
        let (routed, _) = reroute_session_ids(&c, "", "new-conn");
        assert_eq!(routed.unwrap().arguments["dbConnId"], "new-conn");
        // 无活动终端（空串）：不改写（该工具本就未 advertised，由 allowed 拦截）。
        let c = call("exec_ssh", json!({ "sessionId": "old-session", "command": "ls" }));
        let (routed, notice) = reroute_session_ids(&c, "", "");
        assert!(routed.is_none());
        assert!(notice.is_empty());
        // 非会话工具（todo_write）：不涉及。
        let c = call("todo_write", json!({ "items": [] }));
        let (routed, notice) = reroute_session_ids(&c, "active-term", "active-conn");
        assert!(routed.is_none());
        assert!(notice.is_empty());
    }

    /// SQLite 只读 PRAGMA 放行/拦截边界。
    #[test]
    fn readonly_pragma_boundaries() {
        // 只读查询放行（含括号参数与小写形式）。
        assert!(is_readonly_sql("PRAGMA table_info(users)"));
        assert!(is_readonly_sql("pragma integrity_check"));
        assert!(is_readonly_sql("PRAGMA  user_version"));
        // 写副作用形式拦截：赋值、写类 PRAGMA、PRAGMA 名单外。
        assert!(!is_readonly_sql("PRAGMA cache_size = 100"));
        assert!(!is_readonly_sql("PRAGMA writable_schema = 1"));
        assert!(!is_readonly_sql("PRAGMA wal_checkpoint(TRUNCATE)"));
    }

    /// 白名单元字符正则必须能正常编译（回归：曾用 `\0` 写法导致 regex crate
    /// 拒绝编译，首次使用 `Lazy` 初始化时直接 panic）。访问 `COMMAND_METACHAR_RE`
    /// 即触发编译，编译失败会让本测试（及所有依赖它的用例）直接报错。
    #[test]
    fn metachar_regex_compiles() {
        assert!(COMMAND_METACHAR_RE.is_match("ls; rm -rf /"));
    }

    /// 查询形态但带写副作用的语句必须被判为"非只读"。
    ///
    /// 注释/多空格/换行都不能绕过（历史缺陷：裸 `contains("INTO OUTFILE")`
    /// 可被 `INTO/**/OUTFILE` 绕过）。
    #[test]
    fn readonly_side_effect_variants() {
        // INTO OUTFILE / DUMPFILE：常规、注释、换行、多空格。
        assert!(!is_readonly_sql(
            "SELECT 'x' INTO OUTFILE '/tmp/pwn'"
        ));
        assert!(!is_readonly_sql(
            "SELECT 'x' INTO/**/OUTFILE '/tmp/pwn'"
        ));
        assert!(!is_readonly_sql("SELECT 'x' INTO\n  OUTFILE '/tmp/pwn'"));
        assert!(!is_readonly_sql("select payload into dumpfile '/tmp/x'"));
        // 有副作用的函数（大小写、函数名与括号间空白都不影响）。
        assert!(!is_readonly_sql("SELECT LOAD_FILE('/etc/passwd')"));
        assert!(!is_readonly_sql("SELECT load_file /*x*/ ('/etc/passwd')"));
        assert!(!is_readonly_sql(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity"
        ));
        assert!(!is_readonly_sql("SELECT setval('s', 1)"));
        assert!(!is_readonly_sql("SELECT lo_import('/etc/passwd')"));
        assert!(!is_readonly_sql(
            "SELECT * FROM dblink('host=x', 'DELETE FROM t') AS r(a int)"
        ));
        // 普通只读查询不受影响（含名字相近的普通标识符）。
        assert!(is_readonly_sql("SELECT id, name FROM users WHERE id = 1"));
        assert!(is_readonly_sql(
            "SELECT * FROM t WHERE note = 'load_file'"
        ));
        assert!(is_readonly_sql("SELECT my_load_file(x) FROM t"));
        assert!(is_readonly_sql("SHOW VARIABLES LIKE 'version'"));
        // 错误原因可读（用于控制台报错）。
        let reason = readonly_side_effect("SELECT 'x' INTO/**/OUTFILE '/tmp/a'")
            .expect("必须识别为副作用");
        assert!(reason.contains("OUTFILE"), "原因应指明 OUTFILE: {reason}");
    }

    /// 引号感知的副作用检测：字面量里的 `#`/`--` 不能把后文当注释吞掉
    /// （历史缺陷：strip_sql_comments 不区分引号，`SELECT '#' INTO OUTFILE …`
    /// 会把真正的 OUTFILE 一起跳过，只读模式漏检）。
    #[test]
    fn readonly_side_effect_quote_aware() {
        // 字面量内的 `#` 之后仍有真实 OUTFILE：必须拦。
        assert!(!is_readonly_sql("SELECT '#' INTO OUTFILE '/tmp/pwn'"));
        assert!(!is_readonly_sql(
            "SELECT '#', LOAD_FILE('/etc/passwd')"
        ));
        // 字面量内的 `--` 同理。
        assert!(!is_readonly_sql(
            "SELECT '--' INTO DUMPFILE '/tmp/pwn'"
        ));
        // MySQL 的 `--` 不带空白时不是注释（是减号），后文 OUTFILE 必须拦。
        assert!(!is_readonly_sql(
            "SELECT 1--2 INTO OUTFILE '/tmp/pwn'"
        ));
        // MySQL 可执行注释 /*! … */ 的内容会被真实执行：保留参与检查。
        assert!(!is_readonly_sql(
            "SELECT 1 /*!50000 INTO OUTFILE '/tmp/pwn' */"
        ));
        // 字符串转义（'' 双写、反斜杠）不能破坏引号配对。
        assert!(!is_readonly_sql(
            "SELECT 'it''s' INTO OUTFILE '/tmp/pwn'"
        ));
        assert!(!is_readonly_sql(
            "SELECT 'a\\'b' INTO OUTFILE '/tmp/pwn'"
        ));
        // 字面量/标识符里的同名文本不该误伤（避免审计类查询被拒）。
        assert!(is_readonly_sql(
            "SELECT sql FROM audit_log WHERE sql LIKE '%INTO OUTFILE%'"
        ));
        assert!(is_readonly_sql("SELECT 'load_file(' AS x"));
        assert!(is_readonly_sql("SELECT 1 AS `INTO OUTFILE`"));
        // 真注释里的 OUTFILE 不执行，不应误判。
        assert!(is_readonly_sql("SELECT 1 -- note INTO OUTFILE /tmp/x"));
        assert!(is_readonly_sql("SELECT 1 /* INTO OUTFILE */"));
    }

    /// 方言差异不能成为绕过的入口：同一语句按多种方言解释，任一命中即拒绝。
    #[test]
    fn readonly_side_effect_dialect_bypasses() {
        // MariaDB 可执行注释 /*M! … */（旧实现只认 MySQL 的 /*!）。
        assert!(!is_readonly_sql(
            "SELECT 1 /*M!100100 INTO OUTFILE '/tmp/pwn' */"
        ));
        // MySQL NO_BACKSLASH_ESCAPES：`'a\'` 是完整字面量，后面的 OUTFILE 真实执行。
        assert!(!is_readonly_sql(
            "SELECT 'a\\' INTO OUTFILE '/tmp/pwn'"
        ));
        // PostgreSQL 的 `#` 是 XOR 运算符，不是注释：后面的函数必须被看到。
        assert!(!is_readonly_sql(
            "SELECT 1 # 0, pg_read_file('/etc/passwd')"
        ));
        // PostgreSQL 美元引号里的引号不能让后续子句被吞掉。
        assert!(!is_readonly_sql(
            "SELECT $$'$$, pg_read_file('/etc/passwd')"
        ));
        assert!(!is_readonly_sql(
            "SELECT $t$'$t$, LOAD_FILE('/etc/passwd')"
        ));
        // 美元引号内的同名文本被正确跳过（不误伤 PG 审计查询）。
        assert!(is_readonly_sql("SELECT $$ nothing here $$ AS s"));
        assert!(is_readonly_sql("SELECT $$INTO OUTFILE$$ AS s"));
    }

    /// PostgreSQL 的"数据修改 CTE"不能靠主语句关键字把写操作藏起来。
    ///
    /// 历史缺陷（2026-11-25 审查 A1/P0）：`sql_first_keyword` 只看括号外的
    /// 主语句关键字，`WITH d AS (DELETE … RETURNING *) SELECT …` 被判为只读，
    /// 在 SQL 控制台只读模式、AI `sql_mode`、MCP 白名单三处免确认放行。
    #[test]
    fn readonly_rejects_data_modifying_cte() {
        for sql in [
            "WITH d AS (DELETE FROM users RETURNING *) SELECT count(*) FROM d",
            "with u as (update accounts set balance = 0 returning id) select * from u",
            "WITH i AS (INSERT INTO audit(log) VALUES ('x') RETURNING id) SELECT * FROM i",
            "WITH m AS (MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1) SELECT 1",
            // 嵌套两层：DELETE 藏在 CTE 里的 CTE 里。
            "WITH a AS (WITH b AS (DELETE FROM t RETURNING *) SELECT * FROM b) SELECT 1",
            // 注释、换行、大小写都不能绕过。
            "WITH d AS (DELETE/**/FROM t RETURNING *) SELECT 1",
            "WITH d AS (\n  DELETE FROM t\n  RETURNING *\n) SELECT 1",
            "WITH d AS (DELETE FROM t RETURNING *) SELECT 1",
        ] {
            assert!(!is_readonly_sql(sql), "数据修改 CTE 被判为只读: {sql}");
            assert!(
                !sql_allowed_by_mode(sql, "readonly"),
                "只读模式放行数据修改 CTE: {sql}"
            );
        }
        // 字面量里的 `#` 不能让后面的真实 DELETE 被当注释吞掉。
        assert!(!is_readonly_sql(
            "WITH d AS (SELECT '#') DELETE FROM t RETURNING 1"
        ));
        // 对照组：主语句在括号外就是 DELETE 的老路径不能因本次改动失效。
        assert!(!is_readonly_sql("WITH cte AS (SELECT 1) DELETE FROM t"));
        assert!(!sql_allowed_by_mode(
            "WITH cte AS (SELECT 1) DELETE FROM t",
            "readonly"
        ));
        // restricted 明确允许 DML：搬数据的惯用法不能被一并拒绝。
        assert!(sql_allowed_by_mode(
            "WITH moved AS (DELETE FROM queue RETURNING *) INSERT INTO archive SELECT * FROM moved",
            "restricted"
        ));
        // 普通 CTE 查询（含字面量里的 DML 字样）不受影响。
        assert!(is_readonly_sql("WITH cte AS (SELECT 1 AS x) SELECT x FROM cte"));
        assert!(is_readonly_sql(
            "WITH cte AS (SELECT * FROM t WHERE kind = 'delete') SELECT * FROM cte"
        ));
        // 原因可读（控制台与 AI 拒绝提示用）。
        let reason = strict_readonly_side_effect(
            "WITH d AS (DELETE FROM users RETURNING *) SELECT count(*) FROM d",
        )
        .expect("必须识别为数据修改 CTE");
        assert!(reason.contains("DELETE"), "原因应指明被藏的语句: {reason}");
    }

    /// `SELECT ... INTO <表>`（PostgreSQL 建表，DDL）必须判非只读；
    /// MySQL 的 `INTO @变量` 与 OUTFILE 走各自的分支。
    #[test]
    fn readonly_rejects_select_into_table() {
        for sql in [
            "SELECT * INTO users_backup FROM users",
            "select * into \"users_backup\" from users",
            "SELECT 1 INTO new_table",
            "SELECT a, b INTO t2 FROM t1 WHERE id > 10",
        ] {
            assert!(!is_readonly_sql(sql), "SELECT INTO 表被判为只读: {sql}");
            assert!(
                !sql_allowed_by_mode(sql, "restricted"),
                "restricted 放行建表: {sql}"
            );
        }
        // MySQL 会话变量赋值：不改库、不建表。
        assert!(is_readonly_sql("SELECT COUNT(*) INTO @cnt FROM t"));
        // OUTFILE/DUMPFILE 仍由更具体的分支拦截。
        let reason = readonly_side_effect("SELECT 'x' INTO OUTFILE '/tmp/x'")
            .expect("必须识别为副作用");
        assert!(reason.contains("OUTFILE"), "原因应指明 OUTFILE: {reason}");
        // 含 into 字样的普通标识符不误伤。
        assert!(is_readonly_sql("SELECT id, into_count FROM t"));
        // INSERT / MERGE 的 INTO 是语法本身，不能当建表拦。
        assert!(sql_allowed_by_mode(
            "INSERT INTO t (a) VALUES (1)",
            "restricted"
        ));
        assert!(sql_allowed_by_mode(
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1",
            "restricted"
        ));
        // EXPLAIN 不执行，其后的 INTO 属于被解释语句，不能误判为建表。
        assert!(sql_allowed_by_mode(
            "EXPLAIN INSERT INTO t (a) VALUES (1)",
            "restricted"
        ));
        assert!(is_readonly_sql("EXPLAIN INSERT INTO t (a) VALUES (1)"));
    }

    /// `nextval()` / advisory 锁写序列或占锁：不算只读，但 restricted 允许 DML。
    #[test]
    fn readonly_rejects_sequence_and_advisory_lock() {
        for sql in [
            "SELECT nextval('order_seq')",
            "SELECT NEXTVAL ( 'order_seq' )",
            "SELECT pg_advisory_lock(42)",
            "SELECT pg_try_advisory_lock(42)",
            "SELECT pg_advisory_xact_lock(42)",
        ] {
            assert!(!is_readonly_sql(sql), "写序列/占锁被判为只读: {sql}");
            assert!(
                !sql_allowed_by_mode(sql, "readonly"),
                "只读模式放行写序列/占锁: {sql}"
            );
        }
        // restricted 下 nextval 是合法 DML 辅助函数，不能误拒。
        assert!(sql_allowed_by_mode(
            "INSERT INTO t (id) VALUES (nextval('s'))",
            "restricted"
        ));
        assert!(sql_allowed_by_mode("SELECT nextval('s')", "restricted"));
        // 名字相近的普通标识符不误伤。
        assert!(is_readonly_sql("SELECT my_nextval(x) FROM t"));
    }

    /// 常见只读查询不能因为副作用检测被误拒（回归护栏）。
    #[test]
    fn readonly_allows_common_queries() {
        for sql in [
            "SELECT * FROM users WHERE name = 'O\\'Brien'",
            "SELECT * FROM users WHERE name = 'O''Brien'",
            "SELECT * FROM t WHERE path LIKE 'C:\\\\temp\\\\%'",
            "SELECT `a`, `b` FROM `t` WHERE `c` = 'x'",
            "SELECT JSON_OBJECT('a', 'b') FROM t",
            "SELECT COUNT(*) FROM t WHERE note <> '#'",
            "SHOW CREATE TABLE users",
            "SHOW VARIABLES LIKE 'version%'",
            "EXPLAIN SELECT * FROM t WHERE id = 1",
            "DESCRIBE users",
            "TABLE users",
            "VALUES ROW(1, 2)",
            "SELECT * FROM t1 JOIN t2 ON t1.id = t2.id",
            "SELECT 'it''s a #hashtag' AS s",
        ] {
            assert!(is_readonly_sql(sql), "常见只读查询被误拒: {sql}");
        }
        // restricted 下带字面量的 DML 也不能被误拒。
        for sql in [
            "INSERT INTO t (a) VALUES ('#x')",
            "UPDATE t SET a = 'load_file(' WHERE id = 1",
            "DELETE FROM t WHERE b = 'INTO OUTFILE'",
        ] {
            assert!(sql_allowed_by_mode(sql, "restricted"), "restricted 误拒: {sql}");
        }
    }

    /// #36：三套词法器收敛到 `script_split::next_span` 之后，首关键字判定认引号。
    ///
    /// 以前字面量里的 `--`、`#` 被当成注释起点，`SELECT '--'; DELETE FROM users`
    /// 剥完"注释"只剩一个 SELECT，后面的 DELETE 根本没被看到。
    #[test]
    fn readonly_gate_is_quote_aware() {
        for sql in [
            "SELECT '--'; DELETE FROM users",
            "SELECT '#'; DROP TABLE users",
            "SELECT 'a -- b' FROM t; UPDATE t SET a = 1",
            "SELECT \"#x\", name FROM t; TRUNCATE TABLE t",
        ] {
            assert!(!sql_allowed_by_mode(sql, "readonly"), "readonly 放行了: {sql}");
            assert!(!is_readonly_sql(sql), "判成只读: {sql}");
        }
        // 字面量里带注释符的普通查询不受影响。
        for sql in [
            "SELECT * FROM t WHERE note = '-- not a comment'",
            "SELECT * FROM t WHERE tag = '#hash'",
        ] {
            assert!(is_readonly_sql(sql), "误拒: {sql}");
        }
    }

    /// #36：多语句逐条判定。以前只看第一条，`SELECT 1; DROP TABLE t` 在只读模式下
    /// 畅通无阻。
    #[test]
    fn readonly_gate_checks_every_statement() {
        for sql in [
            "SELECT 1; DROP TABLE t",
            "SELECT 1;\nDELETE FROM t",
            "SHOW TABLES; UPDATE t SET a = 1; SELECT 2",
            "SELECT 1 -- note\n; ALTER TABLE t ADD c INT",
        ] {
            assert!(!sql_allowed_by_mode(sql, "readonly"), "readonly 放行了: {sql}");
            assert!(!is_readonly_sql(sql), "判成只读: {sql}");
        }
        // restricted 只放开 DML，多语句里的 DDL 照样拦。
        assert!(!sql_allowed_by_mode("INSERT INTO t VALUES (1); DROP TABLE t", "restricted"));
        // 全是查询的多语句照常放行。
        for sql in ["SELECT 1; SELECT 2", "SELECT 1;\nSHOW TABLES"] {
            assert!(sql_allowed_by_mode(sql, "readonly"), "误拒: {sql}");
            assert!(is_readonly_sql(sql), "误拒: {sql}");
        }
    }

    /// #36：`#` 在 MySQL 里是注释、在 PostgreSQL 里是运算符。被 MySQL 解释藏进注释的
    /// 语句，在 PG 解释下会显形——任一种解释下有清单外语句就不放行。
    #[test]
    fn readonly_gate_sees_statements_hidden_behind_hash_comment() {
        assert!(!sql_allowed_by_mode(
            "SELECT 1 # note; DELETE FROM users",
            "readonly"
        ));
        // PG 的按位异或不是注释，普通查询不受影响。
        assert!(sql_allowed_by_mode("SELECT 1 # 2", "readonly"));
    }

    /// #36：没闭合的 `$tag$` 不是合法美元引号，不能把它后面的语句藏起来。
    #[test]
    fn readonly_gate_is_not_fooled_by_unclosed_dollar_quote() {
        assert!(!sql_allowed_by_mode("SELECT $$abc; DELETE FROM users", "readonly"));
        // 闭合的美元引号是字面量，里面的分号不是语句边界。
        assert!(sql_allowed_by_mode("SELECT $$a;b$$", "readonly"));
    }

    /// #36：MySQL 可执行注释的内容会被服务端真实执行，必须参与检查。
    #[test]
    fn readonly_gate_sees_executable_comments() {
        assert!(!is_readonly_sql("SELECT /*! LOAD_FILE('/etc/passwd') */"));
        assert!(!sql_allowed_by_mode("SELECT 1 /*! ; DELETE FROM users */", "readonly"));
        // 普通块注释里的内容不执行，照旧忽略。
        assert!(is_readonly_sql("SELECT 1 /* ; DELETE FROM users */"));
    }

    /// #36：危险判定同样逐条语句。第二条语句是无 WHERE 的 DELETE 也要提示。
    #[test]
    fn confirm_reason_checks_every_statement() {
        assert_eq!(
            sql_confirm_reason("SELECT 1; DROP TABLE t").as_deref(),
            Some("DROP 不可逆")
        );
        assert_eq!(
            sql_confirm_reason("DELETE FROM a WHERE id = 1; DELETE FROM b").as_deref(),
            Some("DELETE 未带 WHERE 子句，会清空整表")
        );
        assert_eq!(
            sql_confirm_reason("SELECT 1; EXPLAIN ANALYZE DELETE FROM t").as_deref(),
            Some("EXPLAIN ANALYZE 会真实执行被解释语句")
        );
        assert!(sql_confirm_reason("SELECT 1; SELECT 2").is_none());
    }

    /// 各类 shell 分隔符/重定向/命令替换必须被判定为"非白名单"（防拼接绕过）。
    #[test]
    fn whitelist_rejects_metachars() {
        let wl: Vec<String> = vec!["ls".into(), "cat".into()];
        // 注释里记录的注入场景：换行拆分后 token 恰好命中白名单项。
        assert!(!is_whitelisted("ls\nrm -rf /", &wl));
        assert!(!is_whitelisted("ls; rm -rf /", &wl));
        assert!(!is_whitelisted("cat a.txt | rm -rf /", &wl));
        assert!(!is_whitelisted("ls && whoami", &wl));
        assert!(!is_whitelisted("ls $(whoami)", &wl));
        assert!(!is_whitelisted("echo `whoami`", &wl));
        assert!(!is_whitelisted("ls > out", &wl));
        assert!(!is_whitelisted("cat x >> log", &wl));
        // NUL 字符（`\x00`）：命令字符串不应含 NUL，出现即拒绝。
        assert!(!is_whitelisted("ls\x00rm -rf /", &wl));
        assert!(!is_whitelisted("cat x &", &wl));
    }

    /// 纯白名单命令（无元字符、前缀命中）应放行；大小写不敏感。
    #[test]
    fn whitelist_accepts_simple_commands() {
        let wl: Vec<String> = vec!["systemctl".into(), "docker ps".into()];
        assert!(is_whitelisted("systemctl status nginx", &wl));
        assert!(is_whitelisted("SYSTEMCTL status", &wl));
        assert!(is_whitelisted("docker ps -a", &wl));
        // 未命中白名单的普通命令：无元字符但不在白名单 → false。
        assert!(!is_whitelisted("reboot now", &wl));
        assert!(!is_whitelisted("", &wl));
        // 白名单前缀必须 ≥2 字符且以空格/结尾对齐，单字符 "s" 不允许。
        let wl_short: Vec<String> = vec!["s".into()];
        assert!(!is_whitelisted("systemctl status", &wl_short));
        // 白名单项是命令前缀时需 token 边界：白名单 "sys" 不命中 "systemctl"。
        let wl_prefix: Vec<String> = vec!["sys".into()];
        assert!(is_whitelisted("sys", &wl_prefix));
        assert!(!is_whitelisted("systemctl status", &wl_prefix));
    }

    /// 默认白名单是安全边界：可写 / 可执行 / 交互式命令一律不得出现。
    ///
    /// 历史缺陷（2026-11-25 审查 A2）：默认表里有 `find`/`awk`/`ip`/`mount`/
    /// `date`/`env`/`journalctl`/`top` 等，白名单模式下 `find … -delete`、
    /// `awk 'BEGIN{system(…)}'`、`ip link set eth0 down` 全部免确认执行。
    #[test]
    fn default_whitelist_excludes_unsafe_commands() {
        let wl = crate::config::default_command_whitelist();
        // 自检：每个条目本身必须能命中（避免写错格式导致条目永远不生效）。
        for entry in &wl {
            assert!(is_whitelisted(entry, &wl), "默认条目无法命中自身: {entry}");
        }
        // 可写 / 可执行任意命令 / 接管终端的形态：一律不得免确认。
        for cmd in [
            "find /data/logs -name \"*.log\" -delete",
            "find . -exec rm -rf {} +",
            "awk 'BEGIN{system(\"id\")}'",
            "sort -o /etc/passwd /dev/null",
            "ip link set eth0 down",
            "ip addr add 10.0.0.1/24 dev eth0",
            "ip -br link set eth0 down",
            "ip -br addr add 10.0.0.1/24 dev eth0",
            "ifconfig eth0 down",
            "mount -o remount,rw /",
            "date -s 2020-01-01",
            "hostname evil",
            "env rm -rf /data",
            "printenv",
            "journalctl --vacuum-time=1s",
            "top",
            "htop",
            "less /etc/passwd",
            "sed -n 1p /etc/passwd",
        ] {
            assert!(!is_whitelisted(cmd, &wl), "默认白名单不应放行: {cmd}");
        }
        // 常见只读命令仍免确认（收紧不能把功能削没）。
        for cmd in [
            "df -h",
            "du -sh /var/log",
            "free -m",
            "ps aux",
            "ls -la /var/log",
            "grep -n error /var/log/app.log",
            "ss -tulnp",
            "netstat -anp",
            "ip addr show eth0",
            "ip -br link",
            "systemctl status nginx",
            "docker ps -a",
            "lsblk",
            "fdisk -l",
        ] {
            assert!(is_whitelisted(cmd, &wl), "只读命令应免确认: {cmd}");
        }
        // `journalctl`（--vacuum-* 会删日志）已移出默认表：只读用法也需确认一次。
        assert!(!is_whitelisted("journalctl -u nginx --no-pager", &wl));
    }

    /// `ip` 的子命令位置随全局选项漂移，按前缀放行会漏到写操作。
    ///
    /// 历史缺陷（2026-11-26 审查 P1）：`ip -br link` 只有 3 个 token，
    /// `ip -br link set eth0 down` 的前 3 个 token 与之相同，白名单模式下免确认执行。
    #[test]
    fn whitelist_ip_entries_do_not_extend_past_show() {
        let wl: Vec<String> = vec!["ip -br link".into(), "ip addr show".into(), "ip link".into()];
        // 完全相同：放行。
        assert!(is_whitelisted("ip -br link", &wl));
        assert!(is_whitelisted("ip link", &wl));
        // 以 show 结尾的条目可以带过滤参数。
        assert!(is_whitelisted("ip addr show dev eth0", &wl));
        // 其余条目一旦多出 token 就不再命中：`set` / `add` / `delete` 都是写操作。
        for cmd in [
            "ip -br link set eth0 down",
            "ip -br link delete eth0",
            "ip link set eth0 up",
            "ip link add veth0 type veth",
        ] {
            assert!(!is_whitelisted(cmd, &wl), "`ip` 条目不应放行: {cmd}");
        }
        // 第 4 步的"条目是命令前缀"同样不适用于 `ip`。
        let wl_short: Vec<String> = vec!["ip -br".into()];
        assert!(!is_whitelisted("ip -br link set eth0 down", &wl_short));
        // 「加白名单」对 `ip` 写入整条命令，写进去的条目必须真的命中原命令。
        let p = whitelist_prefix_for("ip -br link set eth0 down").unwrap();
        assert_eq!(p, "ip -br link set eth0 down");
        assert!(is_whitelisted(
            "ip -br link set eth0 down",
            std::slice::from_ref(&p)
        ));
        assert!(!is_whitelisted("ip -br link set eth1 down", &[p]));
    }

    /// 条目本身没带子命令（默认表的 `ip -br addr` / `ip -br link`）：后面跟只读的
    /// show / list / 过滤操作数时照常放行，不能因为收紧把常用的只读形态误伤。
    #[test]
    fn whitelist_ip_default_entries_still_allow_readonly_forms() {
        let wl = crate::config::default_command_whitelist();
        for cmd in [
            "ip -br addr show",
            "ip -br addr show dev eth0",
            "ip -br link show eth0",
            "ip -br link up",
            "ip -br addr",
            "ip addr show",
        ] {
            assert!(is_whitelisted(cmd, &wl), "只读形态应免确认: {cmd}");
        }
        for cmd in [
            "ip -br addr add 10.0.0.1/24 dev eth0",
            "ip -br addr del 10.0.0.1/24 dev eth0",
            "ip -br link set eth0 down",
            "ip -br link down eth0",
        ] {
            assert!(!is_whitelisted(cmd, &wl), "写操作不应放行: {cmd}");
        }
    }

    /// 包装前缀与绝对路径形式的 `ip` 走同一条规则，否则前缀匹配会把漏洞重新打开。
    ///
    /// 历史缺陷（2026-11-26 复查）：只认首 token 为 `ip`，`sudo ip -br link` 经
    /// 「加白名单」收窄成 `sudo ip -br`，此后 `sudo ip -br link set eth0 down`
    /// 照旧按前缀放行；`/sbin/ip -br link …` 则直接落回普通前缀匹配。
    #[test]
    fn whitelist_ip_rule_covers_wrapped_and_absolute_forms() {
        // 「加白名单」：包装过的 ip 命令整条写入，不会只留下前 3 个 token。
        assert_eq!(
            whitelist_prefix_for("sudo ip -br link").unwrap(),
            "sudo ip -br link"
        );
        assert_eq!(
            whitelist_prefix_for("/sbin/ip -br link set eth0 down").unwrap(),
            "/sbin/ip -br link set eth0 down"
        );
        // 绝对路径：默认表的 `ip -br link` 不能放行它的写操作。
        let wl = crate::config::default_command_whitelist();
        assert!(!is_whitelisted(
            "/sbin/ip -br link set eth0 down",
            &wl
        ));
        assert!(!is_whitelisted("/usr/sbin/ip -br addr add 10.0.0.1/24 dev eth0", &wl));
        // 包装过：即使有人手工写了一条过宽的 `sudo ip -br`，也不能按前缀放行。
        let broad: Vec<String> = vec!["sudo ip -br".into(), "timeout 60 ip".into()];
        for cmd in [
            "sudo ip -br link set eth0 down",
            "sudo -u root ip -br link set eth0 down",
            "timeout 60 ip -br link set eth0 down",
        ] {
            assert!(!is_whitelisted(cmd, &broad), "包装后的 ip 不应放行: {cmd}");
        }
        // 完全相同 / 只读后缀仍然放行。
        let exact: Vec<String> = vec![
            "sudo ip -br link".into(),
            "sudo ip -br addr show".into(),
        ];
        assert!(is_whitelisted("sudo ip -br link", &exact));
        assert!(is_whitelisted("sudo ip -br addr show dev eth0", &exact));
    }

    /// 带包装前缀的命令「加白名单」时整条写入：前 3 个 token 可能还没走到真正的
    /// 命令（`sudo -u root …`），只写它们等于放行该身份下的任意命令。
    #[test]
    fn whitelist_prefix_keeps_wrapped_commands_whole() {
        assert_eq!(
            whitelist_prefix_for("sudo -u root systemctl restart nginx").unwrap(),
            "sudo -u root systemctl restart nginx"
        );
        assert_eq!(
            whitelist_prefix_for("sudo systemctl restart nginx").unwrap(),
            "sudo systemctl restart nginx"
        );
        // 不带包装的命令仍按前 3 个 token 收窄。
        assert_eq!(
            whitelist_prefix_for("systemctl restart nginx").unwrap(),
            "systemctl restart nginx"
        );
        // 整条写入的条目只命中它自己（及在它后面追加参数的命令）。
        let p = whitelist_prefix_for("sudo systemctl restart nginx").unwrap();
        assert!(is_whitelisted("sudo systemctl restart nginx", std::slice::from_ref(&p)));
        assert!(!is_whitelisted("sudo systemctl reboot", &[p]));
    }

    /// 敏感路径：只读命令也不能借白名单把凭据读进上下文。
    #[test]
    fn whitelist_rejects_sensitive_paths() {
        let wl = crate::config::default_command_whitelist();
        for cmd in [
            "cat ~/.ssh/id_rsa",
            "cat /etc/shadow",
            "grep -r token /root/.aws",
            "ls ~/.ssh",
            "head -c 100 /etc/sudoers",
            "cat ~/.kube/config",
            "grep password /etc/gshadow",
            "cat ~/.git-credentials",
        ] {
            assert!(!is_whitelisted(cmd, &wl), "敏感路径不应免确认: {cmd}");
        }
        // 普通路径不受影响。
        assert!(is_whitelisted("cat /var/log/app.log", &wl));
        assert!(is_whitelisted("grep -n error /etc/nginx/nginx.conf", &wl));
        // 名字相近的普通文件不误伤。
        assert!(is_whitelisted("cat /home/u/.sshconfig-backup", &wl));
    }

    /// 「加白名单」写入的是收窄后的前缀，不再只取首 token。
    ///
    /// 历史缺陷（2026-11-25 审查 A3）：批准 `systemctl restart nginx` 写入的是
    /// `systemctl`，此后 `systemctl reboot` 也免确认。
    #[test]
    fn whitelist_prefix_is_narrowed() {
        // 纯只读命令（内置默认项）：只写程序名。
        assert_eq!(whitelist_prefix_for("df -h").unwrap(), "df");
        assert_eq!(
            whitelist_prefix_for("grep -n error app.log").unwrap(),
            "grep"
        );
        // 非只读命令：写入前 3 个 token，而不是程序名。
        assert_eq!(
            whitelist_prefix_for("systemctl restart nginx").unwrap(),
            "systemctl restart nginx"
        );
        assert_eq!(
            whitelist_prefix_for("rm -rf /tmp/build").unwrap(),
            "rm -rf /tmp/build"
        );
        // 单 token 的非只读程序：拒绝（无法约束子命令）。
        for cmd in ["systemctl", "rm", "docker", "mv"] {
            assert!(whitelist_prefix_for(cmd).is_err(), "应拒绝裸程序名: {cmd}");
        }
        // 元字符 / 敏感路径 / 危险命令 / 空串：拒绝（写进去也不会命中，属假承诺）。
        for cmd in [
            "ls; rm -rf /",
            "cat ~/.ssh/id_rsa",
            "rm -rf /",
            "systemctl restart nginx && reboot",
            "",
        ] {
            assert!(whitelist_prefix_for(cmd).is_err(), "应拒绝: {cmd}");
        }
        // 写入的前缀必须真的能命中白名单（否则提示"已加入"仍是假的）。
        let p = whitelist_prefix_for("systemctl restart nginx").unwrap();
        assert!(is_whitelisted("systemctl restart nginx", &[p.clone()]));
        // 收窄后的前缀不能覆盖同程序的其它子命令。
        assert!(!is_whitelisted("systemctl reboot", &[p]));
    }

    /// `rm` 的破坏性写法：flag 任意排列都要识别（老实现只认 `-rf`/`-fr` 两种顺序）。
    #[test]
    fn dangerous_detects_root_rm_variants() {
        let arg = |cmd: &str| serde_json::json!({ "command": cmd });
        for cmd in [
            "rm -rf /",
            "rm -fr /",
            "rm -r -f /",
            "rm -f -r /",
            "rm --recursive --force /",
            "rm -Rf /*",
            "rm -rf //",
            "sudo rm -rf /",
            "cd /tmp && rm -rf /",
        ] {
            assert!(is_dangerous("exec_ssh", &arg(cmd), None), "未识别: {cmd}");
        }
        // 非根路径的 rm 不误判（普通清理仍由用户确认一次即可）；
        // `rm -rf *` 是删当前目录内容，不是根路径——不在这里判危险。
        for cmd in ["rm -rf /tmp/build", "rm -rf ./target", "rm -f a.txt", "rm -rf *"] {
            assert!(!is_dangerous("exec_ssh", &arg(cmd), None), "误判: {cmd}");
        }
        // 堡垒机在同一台主机执行 shell 命令，必须走同一套危险判定。
        assert!(is_dangerous(
            "bastion_session_exec",
            &arg("rm -r -f /"),
            None
        ));
        assert!(is_dangerous("bastion_session_exec", &arg("mkfs.ext4 /dev/sda"), None));
    }

    /// `ss -K` / `--kill` 会终止连接：`ss` 留在默认白名单里（只读用法很常见），
    /// 写操作形态必须判为危险——白名单模式下仍要人工确认。
    #[test]
    fn dangerous_detects_ss_kill() {
        let arg = |cmd: &str| serde_json::json!({ "command": cmd });
        let d = |cmd: &str| is_dangerous("exec_ssh", &arg(cmd), None);
        for cmd in [
            "ss -K",
            "ss -K dport = 443",
            "ss --kill state established",
            // 短选项可以合并写。
            "ss -tK",
            "ss -Kt sport = :80",
            "sudo ss -K dst 10.0.0.1",
        ] {
            assert!(d(cmd), "未识别: {cmd}");
        }
        // 只读用法不误判：小写 -k 是另一个只读选项。
        for cmd in ["ss -tulnp", "ss -tanp", "ss -s", "ss -lntup", "ss -k", "ss -t -l"] {
            assert!(!d(cmd), "误判: {cmd}");
        }
    }

    /// 存量配置迁移：旧版默认白名单里的不安全条目被移除，用户自加条目保留。
    #[test]
    fn legacy_whitelist_migration_drops_unsafe_defaults() {
        let mut ai = crate::config::AiSettings::default();
        ai.ssh_agent.command_whitelist = vec![
            "df".into(),
            "find".into(),
            "IP".into(), // 大小写不敏感
            "awk".into(),
            "my-custom-tool --status".into(),
        ];
        let removed = crate::config::migrate_unsafe_whitelist(&mut ai);
        assert_eq!(removed.len(), 3, "应移除 find/IP/awk: {removed:?}");
        assert_eq!(
            ai.ssh_agent.command_whitelist,
            vec!["df".to_string(), "my-custom-tool --status".to_string()]
        );
        // 新默认表本身不含任何被移除项。
        let defaults = crate::config::default_command_whitelist();
        for unsafe_entry in ["find", "awk", "ip", "mount", "date", "env", "sed", "top"] {
            assert!(
                !defaults.iter().any(|w| w.eq_ignore_ascii_case(unsafe_entry)),
                "新默认表不应包含 {unsafe_entry}"
            );
        }
        // 幂等：再跑一次不产生新的移除。
        assert!(crate::config::migrate_unsafe_whitelist(&mut ai).is_empty());
    }

    /// `sed -i` 静默改写文件，必须被 is_dangerous 标记（前缀白名单无法区分
    /// 只读 sed 与改文件的 sed -i，由危险正则兜底拦截）。
    #[test]
    fn dangerous_detects_sed_inplace() {
        let arg = |cmd: &str| serde_json::json!({ "command": cmd });
        assert!(is_dangerous("exec_ssh", &arg("sed -i 's/a/b/' /etc/hosts"), None));
        assert!(is_dangerous("exec_ssh", &arg("sed -ri 's/a/b/g' app.conf"), None));
        assert!(is_dangerous("exec_ssh", &arg("sed -i.bak 's/a/b/' notes.txt"), None));
        // 只读 sed（无 -i）不危险。
        assert!(!is_dangerous("exec_ssh", &arg("sed -n '1,5p' log.txt"), None));
        assert!(!is_dangerous("exec_ssh", &arg("sed 's/a/b/' log.txt"), None));
    }

    /// 常规窗口：去掉命令回显、哨兵行与随后的提示符，只留命令输出。
    #[test]
    fn clean_window_normal() {
        let win = "ls; echo __DONE__\nfile1\nfile2\n__DONE__\nuser@host:~$ ";
        assert_eq!(clean_window(win, "ls", "__DONE__"), "file1\nfile2\n");
    }

    /// 输出末尾无换行（printf/echo -n）：哨兵与最后一行输出粘在同一行，
    /// 清理时截到哨兵之前，保住粘在行内的输出。
    #[test]
    fn clean_window_glued_sentinel() {
        let win = "printf abc; echo __DONE__\nabc__DONE__\nuser@host:~$ ";
        assert_eq!(clean_window(win, "printf abc", "__DONE__"), "abc");
    }

    /// 长命令折行把回显行里的哨兵拆成两行：快照里只有哨兵输出行一处完整
    /// 哨兵，清理应剥离折行回显、去掉哨兵行与提示符，只留输出（回归：
    /// 折行导致的历史输出污染 bug）。
    #[test]
    fn clean_window_wrapped_echo() {
        let sentinel = "__XTERM_DONE_eec0e70d3a3acc51__";
        let cmd = "free -h && echo '---'";
        let win = format!(
            "{cmd}; echo __XTERM_DONE_eec0e70d3a\n3acc51__\n              total        used\nMem:            15G\n{sentinel}\n[root@ai158 ~]# "
        );
        let out = clean_window(&win, cmd, sentinel);
        assert_eq!(out.trim(), "total        used\nMem:            15G");
    }

    /// 无回显 shell（回显不匹配）：放弃剥离回显，但仍去掉哨兵行与提示符。
    #[test]
    fn clean_window_no_echo_shell() {
        let win = "tail-of-output\n__DONE__\nuser@host:~$ ";
        assert_eq!(clean_window(win, "cat x", "__DONE__"), "tail-of-output\n");
        // 无回显 shell 且输出末尾无换行：输出与哨兵同处一行。
        let glued = "abc__DONE__\n";
        assert_eq!(clean_window(glued, "printf abc", "__DONE__"), "abc");
    }

    /// 回显行判定：含 `echo <SENTINEL>` 的行是命令回显（命令可能仍在执行），
    /// 纯哨兵行是 echo 的实际输出（命令已结束）。
    #[test]
    fn sentinel_echo_line_detection() {
        let sentinel = "__XTERM_DONE_abc__";
        let marker = format!("echo {sentinel}");
        // 命令回显行：行内含 `echo SENTINEL`。
        let snap = "$ df -h; echo __XTERM_DONE_abc__\n";
        assert!(sentinel_in_echo_line(snap, sentinel, &marker));
        // echo 输出行：哨兵独占一行，不判定为回显。
        let done = "Sizes\n__XTERM_DONE_abc__\nuser@host:~$ ";
        assert!(!sentinel_in_echo_line(done, sentinel, &marker));
        // 哨兵尚未出现。
        assert!(!sentinel_in_echo_line("no sentinel yet\n", sentinel, &marker));
    }

    /// 截断提示面向模型：包含原始字节数与 terminal_snapshot 引导。
    #[test]
    fn truncate_notice_guides_model() {
        let long = "x".repeat(100);
        let out = truncate_output(&long, 16);
        assert!(out.contains("已截断"));
        assert!(out.contains("100"));
        assert!(out.contains("terminal_snapshot"));
        // 未超限时原样返回。
        assert_eq!(truncate_output(&long, 200), long);
    }

    /// 字符边界截断的基础函数：截断点永远不落在一个字符中间。
    #[test]
    fn cut_at_char_boundary_never_splits_a_char() {
        assert_eq!(cut_at_char_boundary("abc", 5), ("abc", false));
        assert_eq!(cut_at_char_boundary("abcdef", 3), ("abc", true));
        // 2 落在「你」中间，回退到 1。
        assert_eq!(cut_at_char_boundary("a你b", 2), ("a", true));
        assert_eq!(cut_at_char_boundary("a你b", 4), ("a你", true));
        assert_eq!(cut_at_char_boundary("你", 0), ("", true));
    }

    /// #32：截断按字节计、落在字符边界上。以前的实现按字节判断却按字符数截断：
    /// 中文输出能返回到上限 3 倍的字节；字节超限而字符数没超的输出一个字不删，
    /// 却被贴上「输出已截断」。
    #[test]
    fn truncation_is_byte_accurate_on_char_boundary() {
        fn head_of(out: &str) -> &str {
            out.split("\n... [输出已截断").next().unwrap()
        }
        let cap = EXEC_OUTPUT_CAP;

        // 恰好等于上限：原样返回，不贴截断提示。
        let exact = "a".repeat(cap);
        assert_eq!(truncate_output_for_mcp(&exact), exact);

        // 全中文（每字 3 字节）：结果不超过上限，且全是完整的字。
        let out = truncate_output_for_mcp(&"中".repeat(cap));
        let head = head_of(&out);
        assert!(out.contains("输出已截断"));
        assert!(head.len() <= cap && !head.is_empty());
        assert!(head.chars().all(|c| c == '中'), "{head:?}");
        assert_eq!(head.len() % 3, 0, "cut must land on a char boundary");

        // 字节超限但字符数低于上限：必须真的截断（旧实现原样返回）。
        let mixed = format!("{}{}", "a".repeat(cap - 4), "汉字你");
        assert!(mixed.chars().count() < cap && mixed.len() > cap);
        let out = truncate_output_for_mcp(&mixed);
        assert!(out.contains("输出已截断"));
        assert!(head_of(&out).len() <= cap);
    }

    /// 独立连接的输出收集：只有确实有输出被丢弃才算超限；截断点不切开字符。
    #[test]
    fn collect_push_marks_overflow_only_when_output_is_dropped() {
        let cap = EXEC_OUTPUT_CAP;

        // 累计恰好等于上限、之后没有数据：不算超限。
        let (mut raw, mut overflow) = (Vec::new(), false);
        push_capped(&mut raw, &vec![b'x'; cap], &mut overflow);
        assert!(!overflow);
        assert_eq!(raw.len(), cap);

        // 再来一个字节：超限，超出部分丢弃。
        push_capped(&mut raw, b"y", &mut overflow);
        assert!(overflow);
        assert_eq!(raw.len(), cap);

        // 多字节字符被切在中间：残缺字符整段去掉，结果仍是合法 UTF-8。
        let (mut raw, mut overflow) = (Vec::new(), false);
        push_capped(&mut raw, &vec![b'x'; cap - 1], &mut overflow);
        push_capped(&mut raw, "中文输出".as_bytes(), &mut overflow);
        assert!(overflow);
        assert_eq!(raw.len(), cap - 1, "the partial 中 must be dropped");
        assert!(std::str::from_utf8(&raw).is_ok());
    }

    /// 「输出已截断」标记必须出现（10-13 遗留）：以前先把输出截到恰好上限字节，
    /// 再用 `len() > 上限` 判断是否截断，永远不成立。
    #[test]
    fn render_exec_output_marks_overflow() {
        let plain = ExecOutput {
            raw: b"hello\n".to_vec(),
            exit_code: Some(0),
            overflow: false,
        };
        assert_eq!(render_exec_output(plain), "hello\n");

        let failed = ExecOutput {
            raw: b"boom\n".to_vec(),
            exit_code: Some(3),
            overflow: false,
        };
        assert_eq!(render_exec_output(failed), "boom\n\n[exit: 3]");

        let overflow = ExecOutput {
            raw: vec![b'x'; EXEC_OUTPUT_CAP],
            exit_code: None,
            overflow: true,
        };
        let out = render_exec_output(overflow);
        assert!(out.contains("[输出已截断"), "{out:.60}…");
        assert!(out.contains("退出码未知"));
        assert!(!out.contains('\u{FFFD}'));
        assert!(out.len() <= EXEC_OUTPUT_CAP + 200);
    }

    /// todo_write 合法清单：归一化、trim、按序保留。
    #[test]
    fn todo_accepts_valid_list() {
        let args = serde_json::json!({
            "todos": [
                { "content": "  检查磁盘占用  ", "status": "pending" },
                { "content": "清理日志", "status": "in_progress" },
                { "content": "重启服务", "status": "completed" }
            ]
        });
        let items = validate_todo_list(&args).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].content, "检查磁盘占用"); // trim
        assert_eq!(items[0].status, "pending");
        assert_eq!(items[1].status, "in_progress");
        assert_eq!(items[2].status, "completed");
        // 空清单合法（任务完成/放弃时清空）。
        assert!(validate_todo_list(&serde_json::json!({ "todos": [] })).unwrap().is_empty());
    }

    /// todo_write 非法清单：缺参数/空内容/重复/非法状态/超长 → 拒绝且带可读错误。
    #[test]
    fn todo_rejects_invalid_lists() {
        // 缺 todos 参数。
        assert!(validate_todo_list(&serde_json::json!({})).is_err());
        // content 为空。
        assert!(validate_todo_list(&serde_json::json!({ "todos": [{ "content": "  ", "status": "pending" }] })).is_err());
        // content 重复。
        assert!(validate_todo_list(&serde_json::json!({ "todos": [
            { "content": "a", "status": "pending" },
            { "content": "a", "status": "completed" }
        ] })).is_err());
        // 非法 status。
        assert!(validate_todo_list(&serde_json::json!({ "todos": [{ "content": "a", "status": "done" }] })).is_err());
        // 缺 status。
        assert!(validate_todo_list(&serde_json::json!({ "todos": [{ "content": "a" }] })).is_err());
        // 超过 50 项。
        let many = serde_json::json!({
            "todos": (0..51).map(|i| serde_json::json!({ "content": format!("任务{i}"), "status": "pending" })).collect::<Vec<_>>()
        });
        assert!(validate_todo_list(&many).is_err());
    }

    /// describe_call 对记账/加载工具给出可读描述。
    #[test]
    fn describe_new_tools() {
        let todo = serde_json::json!({ "todos": [{"content":"x","status":"pending"}] });
        assert_eq!(describe_call("todo_write", &todo), "更新任务清单（1 项）");
        let skill = serde_json::json!({ "name": "磁盘清理" });
        assert_eq!(describe_call("load_skill", &skill), "加载技能: 磁盘清理");
        // 本地技能的附带文件：显示成「技能名/相对路径」。
        let skill_file = serde_json::json!({ "name": "hack", "file": "./RED_TEAM.md" });
        assert_eq!(describe_call("load_skill", &skill_file), "加载技能文件: hack/RED_TEAM.md");
        // is_dangerous：记账/加载工具恒为安全。
        assert!(!is_dangerous("todo_write", &todo, None));
        assert!(!is_dangerous("load_skill", &skill, None));
    }

    /// ask_user_question 合法参数：归一化（trim、可选字段过滤）、多选标记保留。
    #[test]
    fn ask_user_accepts_valid() {
        let args = serde_json::json!({
            "questions": [{
                "id": "port",
                "question": "  目标端口？  ",
                "header": "部署配置",
                "options": [
                    { "label": " 80 (Recommended) ", "description": "HTTP" },
                    { "label": "443" }
                ],
                "multi_select": false
            }]
        });
        let qs = validate_ask_user_questions(&args).unwrap();
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0].id, "port");
        assert_eq!(qs[0].question, "目标端口？"); // trim
        assert_eq!(qs[0].options.len(), 2);
        assert_eq!(qs[0].options[0].label, "80 (Recommended)");
        assert_eq!(qs[0].options[0].description.as_deref(), Some("HTTP"));
        assert!(!qs[0].multi_select);
    }

    /// ask_user_question 非法参数：缺 questions / 超 4 个 / id 重复 / 选项 label 重复/空 → 拒绝。
    #[test]
    fn ask_user_rejects_invalid() {
        // 缺 questions。
        assert!(validate_ask_user_questions(&serde_json::json!({})).is_err());
        // 空数组。
        assert!(validate_ask_user_questions(&serde_json::json!({ "questions": [] })).is_err());
        // 超过 4 个问题。
        let many = serde_json::json!({
            "questions": (0..5).map(|i| serde_json::json!({ "id": format!("q{i}"), "question": "?" })).collect::<Vec<_>>()
        });
        assert!(validate_ask_user_questions(&many).is_err());
        // id 重复。
        assert!(validate_ask_user_questions(&serde_json::json!({
            "questions": [
                { "id": "a", "question": "1" },
                { "id": "a", "question": "2" }
            ]
        })).is_err());
        // question 为空。
        assert!(validate_ask_user_questions(&serde_json::json!({
            "questions": [{ "id": "a", "question": "  " }]
        })).is_err());
        // 选项 label 重复（前端表单以 label 为勾选 key，重复会互相覆盖）。
        assert!(validate_ask_user_questions(&serde_json::json!({
            "questions": [{
                "id": "a",
                "question": "选哪个？",
                "options": [{ "label": "x" }, { "label": "x" }]
            }]
        })).is_err());
        // 选项 label 为空。
        assert!(validate_ask_user_questions(&serde_json::json!({
            "questions": [{ "id": "a", "question": "选哪个？", "options": [{ "label": "  " }] }]
        })).is_err());
    }

    /// 用户回答格式化为 dsh 规范 JSON（回填模型的 tool 结果）。
    #[test]
    fn ask_user_answers_roundtrip() {
        let answers = vec![
            crate::ai::tools::AskUserAnswer {
                id: "port".into(),
                selected: vec!["80".into()],
                custom: None,
            },
            crate::ai::tools::AskUserAnswer {
                id: "note".into(),
                selected: vec![],
                custom: Some("运维要求 https".into()),
            },
        ];
        let text = crate::ai::tools::format_ask_user_answers(&answers);
        // 可解析回 camelCase 字段（模型回填读的就是这个文本）。
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["answers"][0]["id"], "port");
        assert_eq!(parsed["answers"][0]["selected"][0], "80");
        assert_eq!(parsed["answers"][1]["custom"], "运维要求 https");
    }

    /// 危险确认的原因：行尾注释 / 块注释 / 引号表名都不能再绕过
    /// （2026-11-25 审查 A7）。
    #[test]
    fn sql_confirm_reason_catches_commented_destructive() {
        for (sql, must_contain) in [
            // 历史绕过：行尾注释让"表名后紧跟 ; 或结尾"的正则失配。
            ("DELETE FROM users -- 清理", "WHERE"),
            ("DELETE FROM users /* purge */", "WHERE"),
            // 表名带引号后归一化成空白，旧正则同样失配。
            ("DELETE FROM `users`", "WHERE"),
            ("DELETE FROM users", "WHERE"),
            ("DROP/**/TABLE users", "DROP"),
            ("TRUNCATE TABLE logs", "TRUNCATE"),
            ("SELECT * INTO users_backup FROM users", "INTO"),
            ("WITH d AS (DELETE FROM t RETURNING *) SELECT 1", "CTE"),
        ] {
            let reason = sql_confirm_reason(sql)
                .unwrap_or_else(|| panic!("应判定为危险操作: {sql}"));
            assert!(
                reason.contains(must_contain),
                "{sql} 的原因应包含 {must_contain}，实际: {reason}"
            );
        }
        // 不该弹确认的：带 WHERE 的删除、字面量里的危险字样、普通查询。
        for sql in [
            "DELETE FROM users WHERE id = 1",
            "SELECT * FROM users WHERE name = 'DELETE FROM t'",
            "UPDATE users SET name = 'x' WHERE id = 1",
            "SELECT 1",
            "WITH c AS (SELECT 1) SELECT * FROM c",
            "SELECT nextval('s')",
            "USE mydb",
        ] {
            assert!(sql_confirm_reason(sql).is_none(), "不应判危险: {sql}");
        }
    }

    /// 共享终端执行：多行命令用 eval 包成单行，heredoc 不再把终端卡在续行提示符
    /// （2026-11-25 审查 B1）。
    #[test]
    fn visual_exec_text_wraps_multiline_only() {
        // 单行原样写入（保持 Windows OpenSSH / PowerShell 兼容，不加 eval）。
        assert_eq!(visual_exec_text("df -h"), "df -h");
        assert_eq!(visual_exec_text("df -h\n"), "df -h");
        // 多行 / heredoc：包成 eval '<转义>'，整段是一条单引号字符串。
        let w = visual_exec_text("cat <<'EOF'\nhi\nEOF");
        assert!(w.starts_with("eval '"), "{w}");
        assert!(w.ends_with('\''), "{w}");
        // 内部的单引号被转义成 '\''（否则会提前结束字符串）。
        assert!(w.contains(r"'\''"), "单引号应转义: {w}");
        // 结束符 EOF 不再与哨兵拼接，保持原样。
        assert!(w.trim_end().ends_with("EOF'"), "{w}");
        // CRLF（Windows 上复制来的多行命令）归一成 LF，否则 heredoc 结束符带
        // `\r` 永远配不上。
        let crlf = visual_exec_text("cat <<'EOF'\r\nhi\r\nEOF");
        assert!(!crlf.contains('\r'), "CRLF 应归一: {crlf:?}");
        assert!(crlf.contains("\nhi\n"), "{crlf:?}");
    }

    /// 交互式程序不能写进共享终端（会接管终端且无法自动收尾）。
    #[test]
    fn interactive_command_detection() {
        for cmd in [
            "top",
            "htop",
            "less /var/log/app.log",
            "vi /etc/hosts",
            "nano /etc/nginx/nginx.conf",
            "tail -f /var/log/app.log",
            "journalctl -u nginx -f",
            "ping 8.8.8.8",
            "python",
            "bash",
            "sudo su",
            "docker exec -it web sh",
            "docker logs -f web",
            "watch -n1 date",
            "mysql -uroot -p",
        ] {
            assert!(is_interactive_command(cmd), "应识别为交互式: {cmd}");
        }
        for cmd in [
            "df -h",
            "tail -n 200 /var/log/app.log",
            "ping -c 4 8.8.8.8",
            "top -b -n1",
            "python script.py",
            "python -c \"print(1)\"",
            "bash deploy.sh",
            "mysql -e \"SELECT 1\"",
            "docker ps",
            "docker logs --tail 100 web",
            "journalctl -u nginx --no-pager",
            "systemctl status nginx",
        ] {
            assert!(!is_interactive_command(cmd), "不应识别为交互式: {cmd}");
        }
    }
}
