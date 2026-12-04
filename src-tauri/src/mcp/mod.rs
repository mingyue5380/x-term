//! MCP（Model Context Protocol）服务端。
//!
//! 把 X-Term 管理的 SSH 服务器和 MySQL 数据库通过标准 MCP（JSON-RPC 2.0 over
//! HTTP + SSE）暴露给外部 MCP 客户端（Claude Desktop、Cursor 等）。
//!
//! 每个 kind（SSH / DB）支持以下资源模式（`resource_mode`）：
//! - `bound`（默认）：绑定一个本地资源（SSH 会话 / DB profile），工具参数只传
//!   command/sql，目标与凭据从本地解析。其中 SSH 绑定会话配置时，`exec_ssh` 复用
//!   缓存的已认证连接（见 [`conn`]），每条命令仍各开一个 exec 通道。
//! - `client`（客户端直连）：无需绑定实例，目标与凭据（host/port/username/password）
//!   由调用方在工具参数中传入，凭据即用即弃、不存储不落日志。
//! - `multi`（多机 / 多会话模式，SSH 与 DB）：绑定一组资源（用户勾选授权：SSH 为
//!   会话、DB 为数据库连接），工具必传 `target`（授权目标的展示名，schema 附 enum
//!   约束，重名自动加 `#序号` 后缀），由外部 AI 自行决定每次调用落在哪个目标上
//!   （DB 场景如跨库联查、把数据从一个库搬到另一个库）；另暴露只读 `list_machines`
//!   （机器地址/标签清单）/ `list_databases`（连接类型/地址/默认库/分组清单）辅助
//!   路由。越权 target 直接拒绝并回显可用清单。
//! - `bastion`（堡垒机模式，仅 SSH）：绑定一个堡垒机 SSH 会话配置（如
//!   JumpServer），以「会话」为单位按需进出资产主机——`bastion_list_hosts`
//!   （资产菜单）/ `bastion_create_session`（进入目标主机，返回 sessionId）/
//!   `bastion_session_exec`（会话内执行）/ `bastion_upload_file`（经会话 shell
//!   以 base64 分块上传本地文件到目标主机）/ `bastion_download_file`（同一通道
//!   反向：分块读回远端文件）/ `bastion_close_session` /
//!   `bastion_list_sessions`。连接模型为「基础连接 + 多 channel」：MFA 只在
//!   建立基础连接时输一次，之后各目标主机复用该已认证连接开 channel；支持
//!   配置「登录后命令」（如 `sudo su -`），会话空闲自动回收，停止服务时全断。
//!
//! # 子模块
//! - [`approval`]：人工确认护栏。`exec_ssh` / `exec_sql` 必须先经 X-Term 用户在前端
//!   确认（emit `mcp:approval_request` → 前端回 `mcp_respond_approval`）才会执行。
//! - [`bastion`]：堡垒机模式的会话管理（目标主机会话 / 哨兵执行 / 空闲回收）。
//! - [`conn`]：已认证 SSH 连接缓存。会话配置 / 多机模式的 `exec_ssh` 与堡垒机
//!   模式的基础连接共用：按会话配置缓存已认证的传输层，空闲回收、换绑与停止
//!   服务时移出（在途调用结束后才真正断开）。
//! - [`exec`]：不依赖活跃终端实例的执行实现（按会话配置解析目标与凭据后执行；
//!   直连模式从工具参数解析目标后执行）；另有 DB 的 SQL 文件工具 `export_sql` /
//!   `source_sql`（导出表或查询结果为本地 SQL 文件 / 执行本地 SQL 文件，引擎见
//!   [`crate::database::sqlfile`]，与 SQL 控制台共用）。
//! - [`server`]：基于 axum 0.7 的 HTTP + SSE 传输，实现 `initialize` / `tools/list`
//!   / `tools/call`，以及本地技能的 `resources/*` / `prompts/*` 两组 JSON-RPC 方法。
//! - [`tools`]：工具定义（tools/list 的 inputSchema）与元信息（名称校验 / 只读性 /
//!   白名单语义 / 日志与确认卡片文案），纯函数层。
//! - [`upload`]：堡垒机会话文件传输（上传 / 下载）的纯逻辑（base64 分块 / 远端
//!   命令拼装 / 输出解析）。
//! - [`zmodem`]：终端标签页绑定模式下的上传 / 下载——把 MCP 的传输接到终端已有的
//!   rz / sz 支持上（登记请求、等前端认领与回报）。
//! - [`skills`]：本地技能库（与 AI 助手共用「设置 › AI › 技能」的技能目录）——
//!   工具 `list_skills` / `load_skill`、资源 `xterm://skill/<技能名>[/<文件>]`、
//!   提示词（每条技能一条斜杠命令）；每个实例可单独开关（`exposeSkills`）。
//!
//! # 安全
//! - 监听地址默认 127.0.0.1（仅本机）；允许配置为 0.0.0.0 / 局域网 IP 对外
//!   开放（如局域网内其他机器上的 MCP 客户端直连），暴露风险由用户自行承担。
//! - 所有请求需携带 Bearer token（`Authorization: Bearer <token>` 或 `?token=`）。
//! - 调用是否需要人工确认由运行模式决定，默认「自动运行」（命令 / SQL / 列目录
//!   全部自动执行）；可切换为「手动运行」（全部人工确认）或「白名单运行」
//!   （SSH=命令白名单 / DB=只读 SQL 自动放行，其余人工确认）；
//!   **文件工具（upload_file / download_file / bastion_upload_file /
//!   bastion_download_file，以及 DB 的 export_sql / source_sql）例外**：本地路径
//!   不做沙箱（外部客户端把本机文件传到 S3/SFTP、把表导出成本地 SQL 文件都是
//!   功能刚需；source_sql 还会执行文件里的全部 SQL），故「白名单运行」和
//!   「自动运行」下强制人工确认——确认卡片展示完整的本地/远端路径与目标，用户
//!   可见可控；「完全访问」模式则按用户显式选择连这些确认一并跳过。
//! - client 模式下密码不落日志、不写入确认事件（确认浮层参数副本已剔除 password）。
//! - 本地技能是只读内容、且受技能根目录沙箱约束：读取不经人工确认，但照常进
//!   执行日志与审计。实例监听在对外地址时，持 token 的客户端都能读到技能目录里的
//!   文本文件——不希望某个实例暴露就在 MCP 页关掉它的「暴露本地技能」。

pub mod approval;
pub mod bastion;
pub mod conn;
pub mod exec;
pub mod server;
pub mod skills;
pub mod tools;
pub mod upload;
pub mod zmodem;

pub use approval::McpKind;
pub use server::{mcp_server_status, start_mcp_server, stop_mcp_server, McpServerStatus};
