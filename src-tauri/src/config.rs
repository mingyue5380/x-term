//! 全局设置（settings.json）。
//!
//! 设置以 JSON 文件形式存储（用户可手动编辑、版本管理友好）。包含：
//! - 终端外观与行为（主题、字体、滚动等）；
//! - AI provider 列表与当前激活项；
//! - 其他全局偏好。

use serde::{Deserialize, Serialize};

use crate::ai::provider::ProviderConfig;
use crate::error::AppResult;
use crate::state::AppState;
use crate::storage::json_store;

/// 终端外观与行为设置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSettings {
    /// 主题名："dark" | "light" | "solarized-dark" | ...
    #[serde(default = "default_theme")]
    pub theme: String,
    /// 终端配色方案 id（前端预设）。空 = 按主题明暗回退默认配色。
    #[serde(default)]
    pub color_scheme: String,
    /// 字体族。
    #[serde(default = "default_font_family")]
    pub font_family: String,
    /// 字号。
    #[serde(default = "default_font_size")]
    pub font_size: u16,
    /// 行高倍数。
    #[serde(default = "default_line_height")]
    pub line_height: f32,
    /// 滚屏最大行数（0 = 无限）。
    #[serde(default = "default_scrollback")]
    pub scrollback: u32,
    /// 选中即复制。
    #[serde(default = "default_copy_on_select")]
    pub copy_on_select: bool,
    /// 右键直接粘贴（PuTTY 风格；关闭时右键弹出上下文菜单）。
    #[serde(default)]
    pub right_click_paste: bool,
    /// 是否启用 Webgl 渲染。
    #[serde(default = "default_enable_webgl")]
    pub enable_webgl: bool,
    /// SSH 空闲断开时间（分钟）：终端空闲（无服务端输出）超过此时长自动断开。
    /// 0 表示永不自动断开。作用于所有 SSH 连接（终端 / SFTP / 隧道 / AI 执行）。
    #[serde(default = "default_ssh_idle_timeout_minutes")]
    pub ssh_idle_timeout_minutes: u32,
    /// SSH 保活间隔（秒）：超过该时长未收到服务端数据即发送保活包（等价于
    /// OpenSSH 的 `ServerAliveInterval`），防止服务端空闲策略或中间 NAT/防火墙
    /// 掐断闲置连接。0 表示不发送保活包。作用于所有 SSH 连接。
    #[serde(default = "default_ssh_keepalive_secs")]
    pub ssh_keepalive_secs: u32,
    /// SSH 连接超时（秒）：TCP 建连 + SSH 握手（含密钥交换）超过此时长判定连接失败。
    /// 0 表示永不超时。作用于所有 SSH 连接（终端 / SFTP / 隧道 / AI 执行）。
    #[serde(default = "default_ssh_connect_timeout_secs")]
    pub ssh_connect_timeout_secs: u32,
    /// 本地终端默认 Shell："cmd" | "powershell" | "git-bash"。
    /// 「本地终端」按钮按此默认启动；本机不可用时回退 cmd。
    #[serde(default = "default_local_shell")]
    pub local_shell: String,
    /// 桌面客户端选择（VNC / RDP 各自独立：程序内嵌或系统客户端）。
    #[serde(default = "default_desktop_clients")]
    pub desktop_clients: DesktopClients,
    /// 内嵌 RDP 是否校验服务器证书（严格模式：系统信任根验证证书链）。
    /// 默认 false：与官方 Gateway 客户端一致不校验（凭据经 CredSSP 保护）。
    #[serde(default)]
    pub rdp_verify_cert: bool,
    /// 默认下载目录（终端 sz / SFTP / 对象存储下载共用）。
    /// 空 = 每次下载弹保存对话框选择路径；
    /// 非空 = 直接落盘到该目录（同名文件自动加 " (n)" 后缀）。
    /// alias 兼容旧字段名 `zmodemDownloadDir`（历史版本仅 ZMODEM 使用）。
    #[serde(default, alias = "zmodemDownloadDir")]
    pub download_dir: String,
    /// 终端智能补全：输入时按历史命令 + 快捷命令给出建议弹窗。
    #[serde(default = "default_suggest_history")]
    pub suggest_history: bool,
    /// 智能补全附带 AI 建议项（占位显示，方向键选中才真正调用模型）。
    #[serde(default = "default_suggest_ai")]
    pub suggest_ai: bool,
    /// 安全粘贴：多行 / 危险内容粘贴前弹确认。
    #[serde(default = "default_true")]
    pub paste_confirm: bool,
    /// 终端输出日志落盘（logs/ 目录，"可打印文本"模式）。对之后新建的
    /// 终端会话生效。
    #[serde(default)]
    pub output_log: bool,
    /// 终端字符编码（远端服务器的 locale 编码，如 "gbk"）。
    ///
    /// 输出方向由前端按此设置流式解码；输入方向由 `terminal_write` 转换
    /// （本地终端 ConPTY 恒 UTF-8，不受影响）。默认 "utf-8" 不转码。
    #[serde(default = "default_terminal_encoding")]
    pub encoding: String,
}

/// 内嵌桌面客户端模式常量（终端页标签页打开，无需安装客户端）。
pub const DESKTOP_CLIENT_APP: &str = "app";
/// 系统桌面客户端模式常量（RDP: mstsc / VNC: vncviewer）。
pub const DESKTOP_CLIENT_SYSTEM: &str = "system";

/// 桌面客户端选择（VNC / RDP 各自独立）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopClients {
    /// VNC 客户端模式："app"（程序内嵌 noVNC）| "system"（系统 vncviewer）。
    #[serde(default = "default_vnc_client_mode")]
    pub vnc: String,
    /// RDP 客户端模式："app"（程序内嵌 IronRDP）| "system"（系统 mstsc）。
    #[serde(default = "default_rdp_client_mode")]
    pub rdp: String,
}

fn default_theme() -> String {
    "dark".into()
}
fn default_font_family() -> String {
    "Consolas, 'Cascadia Code', 'Courier New', monospace".into()
}
fn default_font_size() -> u16 {
    14
}
fn default_line_height() -> f32 {
    1.2
}
fn default_scrollback() -> u32 {
    10000
}
fn default_copy_on_select() -> bool {
    true
}
fn default_enable_webgl() -> bool {
    true
}
fn default_suggest_history() -> bool {
    false
}
fn default_suggest_ai() -> bool {
    false
}
fn default_ssh_idle_timeout_minutes() -> u32 {
    30
}
/// 默认 SSH 保活间隔（秒），与 OpenSSH 常见的 ServerAliveInterval 30 秒一致。
fn default_ssh_keepalive_secs() -> u32 {
    30
}
/// 默认 SSH 连接超时（秒），与 OpenSSH 的 ConnectTimeout 惯例一致（10s 偏短，
/// 跨网段易误判，取 15s）。
fn default_ssh_connect_timeout_secs() -> u32 {
    15
}
/// 默认本地终端 Shell：cmd 恒可用，作为兜底。
fn default_local_shell() -> String {
    "cmd".into()
}
/// 默认 VNC 客户端模式：程序内嵌（保持当前行为）。
fn default_vnc_client_mode() -> String {
    DESKTOP_CLIENT_APP.into()
}
/// 默认 RDP 客户端模式：系统 mstsc（保持当前行为；内嵌 RDP 为新增可选）。
fn default_rdp_client_mode() -> String {
    DESKTOP_CLIENT_SYSTEM.into()
}
/// 默认桌面客户端选择。
fn default_desktop_clients() -> DesktopClients {
    DesktopClients::default()
}

impl Default for DesktopClients {
    fn default() -> Self {
        Self {
            vnc: default_vnc_client_mode(),
            rdp: default_rdp_client_mode(),
        }
    }
}

impl Default for TerminalSettings {
    fn default() -> Self {
        Self {
            theme: default_theme(),
            color_scheme: String::new(),
            font_family: default_font_family(),
            font_size: default_font_size(),
            line_height: default_line_height(),
            scrollback: default_scrollback(),
            copy_on_select: default_copy_on_select(),
            right_click_paste: false,
            enable_webgl: default_enable_webgl(),
            ssh_idle_timeout_minutes: default_ssh_idle_timeout_minutes(),
            ssh_keepalive_secs: default_ssh_keepalive_secs(),
            ssh_connect_timeout_secs: default_ssh_connect_timeout_secs(),
            local_shell: default_local_shell(),
            desktop_clients: default_desktop_clients(),
            rdp_verify_cert: false,
            download_dir: String::new(),
            suggest_history: default_suggest_history(),
            suggest_ai: default_suggest_ai(),
            paste_confirm: default_true(),
            output_log: false,
            encoding: default_terminal_encoding(),
        }
    }
}

// ===========================================================================
// 快捷命令 / 快捷键
// ===========================================================================

/// 一条快捷命令。
///
/// 既作为"终端底部快捷命令栏"的一个按钮，也（可选）绑定一个全局快捷键。
/// 按下按钮或触发快捷键时，把 `command` 文本发送到当前活动终端。
///
/// `command` 支持占位符（前端解析，MVP 不强制）：
/// - `{host}` / `{user}` / `{port}`：当前会话对应字段。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShortcutCommand {
    /// 唯一 id（前端生成 uuid）。
    pub id: String,
    /// 显示名称（按钮文字）。
    pub label: String,
    /// 要发送的命令文本（不含换行；执行时自动追加换行）。
    pub command: String,
    /// 可选的快捷键组合，如 "Ctrl+1" / "F1" / "Ctrl+Shift+R"。
    /// 为空表示仅作为按钮、不绑定按键。
    #[serde(default)]
    pub shortcut: Option<String>,
    /// 所属分组名称。为空表示未分组。
    #[serde(default)]
    pub group: Option<String>,
}

/// 快捷键设置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShortcutSettings {
    /// 快捷命令列表。
    #[serde(default)]
    pub commands: Vec<ShortcutCommand>,
    /// 有序分组名列表（用于前端标签页排序）。
    #[serde(default)]
    pub groups: Vec<String>,
    /// 应用级快捷键绑定（action -> 组合键）。键为动作名（如 "newTab"），
    /// 值为组合键字符串（如 "Ctrl+T"）。前端读取并在全局 keydown 中分发。
    /// 老配置文件没有此字段时使用 `default_app_shortcuts`。
    #[serde(default = "default_app_shortcuts")]
    pub app: std::collections::BTreeMap<String, String>,
    /// 终端快捷命令栏是否展开（多行换行显示全部命令）。
    /// 展开/折叠状态持久化，重启后保持。
    #[serde(default)]
    pub expanded: bool,
}

/// 默认应用级快捷键（与前端 `APP_SHORTCUT_METAS` 保持一致）。
fn default_app_shortcuts() -> std::collections::BTreeMap<String, String> {
    let mut m = std::collections::BTreeMap::new();
    m.insert("newTab".into(), "Ctrl+T".into());
    m.insert("closeTab".into(), "Ctrl+W".into());
    m.insert("nextTab".into(), "Ctrl+Tab".into());
    m.insert("prevTab".into(), "Ctrl+Shift+Tab".into());
    m.insert("copy".into(), "Ctrl+Shift+C".into());
    m.insert("paste".into(), "Ctrl+Shift+V".into());
    m.insert("toggleAi".into(), "Ctrl+I".into());
    m.insert("search".into(), "Ctrl+F".into());
    m.insert("focusSessions".into(), "Ctrl+P".into());
    m
}

/// 一条可复用 skill（由历史对话总结生成，注入对应 domain 的 system prompt）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillConfig {
    /// 唯一 id。
    pub id: String,
    /// 展示标题。
    pub title: String,
    /// skill 内容（直接作为系统提示词片段注入）。
    pub content: String,
    /// 所属助手域："ssh" | "db"。注入时只取匹配当前 domain 的。
    pub domain: String,
    /// 是否启用。禁用的 skill 不注入 prompt。
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// 终端字符编码默认值（UTF-8，不转码）。
fn default_terminal_encoding() -> String {
    "utf-8".to_string()
}

/// AI 设置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiSettings {
    /// 已配置的 provider 列表（含 api key 等）。
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
    /// 当前激活的 provider 在列表中的 id（用 base_url + model 作为简易标识；
    /// 这里直接存索引或唯一字段）。简化：存 active provider 的 (kind, model)。
    #[serde(default)]
    pub active: Option<String>,
    /// SSH 智能体配置（exec_ssh 工具）。
    #[serde(default = "pristine_ssh_agent")]
    pub ssh_agent: SshAgentSettings,
    /// SQL 智能体配置（exec_sql 工具）。
    #[serde(default = "pristine_sql_agent")]
    pub sql_agent: SqlAgentSettings,
    /// 本地文件读写配置（read_file / write_file / list_files 工具）。
    #[serde(default)]
    pub file_access: FileAccessSettings,
    /// 可复用 skill 列表（由对话总结生成，注入对应 domain 的 system prompt）。
    #[serde(default)]
    pub skills: Vec<SkillConfig>,
    /// 本地技能目录（Agent Skills 格式：`<技能>/SKILL.md`，见
    /// [`crate::ai::local_skills`]）。空串 = 未配置。配置后智能体可按需加载目录
    /// 下的技能，三个助手域共用。
    #[serde(default)]
    pub local_skills_dir: String,
    /// 是否把本地技能的名称 + 描述注入智能体提示词（模型据此判断该加载哪个
    /// 技能）。关闭后只有用户在 AI 面板里手动勾选的本地技能生效。
    #[serde(default = "default_true")]
    pub local_skills_catalog: bool,

    // === 向后兼容：旧字段（已迁移到 ssh_agent）。保留字段以便读取旧 settings.json，
    //     迁移逻辑见 [`migrate_legacy_ai`]。序列化时跳过写出，避免数据重复丢失。 ===
    #[serde(default, skip_serializing)]
    pub command_whitelist: Vec<String>,
    #[serde(default, skip_serializing)]
    pub auto_approve_whitelist: bool,
    #[serde(default, skip_serializing)]
    pub terminal_visualization: bool,
}

impl Default for AiSettings {
    fn default() -> Self {
        Self {
            providers: Vec::new(),
            active: None,
            ssh_agent: SshAgentSettings::default(),
            sql_agent: SqlAgentSettings::default(),
            file_access: FileAccessSettings::default(),
            skills: Vec::new(),
            local_skills_dir: String::new(),
            local_skills_catalog: true,
            command_whitelist: Vec::new(),
            auto_approve_whitelist: false,
            terminal_visualization: false,
        }
    }
}

/// 工具运行模式（SSH / SQL 智能体各自独立设置）。
///
/// - `"manual"`：所有工具调用都弹确认，等用户批准后才执行；
/// - `"auto"`：所有工具调用自动执行，不弹确认（**含危险操作**；SQL 仍受
///   `sql_mode` 边界约束）；
/// - `"whitelist"`：白名单内（SSH 命令白名单 / SQL 只读查询）且非危险自动执行，
///   其余弹确认（危险操作仍强制确认）。
///
/// 默认 `"auto"`。未知字符串按 `"manual"` 处理（配置容错）；字段缺失见
/// [`absent_run_mode`]。
pub const RUN_MODE_MANUAL: &str = "manual";
pub const RUN_MODE_AUTO: &str = "auto";
pub const RUN_MODE_WHITELIST: &str = "whitelist";

/// 默认运行模式：`"auto"`（命令 / SQL 免确认自动执行）。
fn default_run_mode() -> String {
    RUN_MODE_AUTO.into()
}

/// `run_mode` 字段在配置里**缺失**时的占位值：空串。
///
/// 反序列化不直接落默认值，而是先落空串——旧版「自动放行」开关的迁移
/// （[`migrate_legacy_run_modes`]）必须区分「字段缺失」与「用户显式选了默认值」，
/// 否则默认值一变，迁移结果就跟着漂移。空串只在迁移返回前短暂存在，之后恒为
/// 具体模式。
fn absent_run_mode() -> String {
    String::new()
}

/// SSH 智能体配置（exec_ssh 工具专用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshAgentSettings {
    /// 智能体 `exec_ssh` 命令白名单：命令前缀（如 "df"、"ps"、"systemctl status"）。
    ///
    /// 命中即视为"白名单内"，前端绿色卡片；在 `whitelist` 运行模式下自动放行。
    /// 详见 [`crate::ai::tools::check_command_whitelist`]。
    #[serde(default = "default_command_whitelist")]
    pub command_whitelist: Vec<String>,
    /// 运行模式：`"manual"` 手动 / `"auto"` 自动（默认）/ `"whitelist"` 白名单运行。
    ///
    /// `whitelist` 模式下白名单内且非危险的命令自动执行，其余弹确认；
    /// `auto` 模式全部自动执行（含危险命令，用户需自行承担风险）。
    /// 字段缺失时先落空串，见 [`absent_run_mode`]。
    #[serde(default = "absent_run_mode")]
    pub run_mode: String,
    /// 旧字段（v0.1 时代的"白名单内自动放行"开关）。仅用于读取旧配置并迁移到
    /// [`Self::run_mode`]，序列化时跳过写出。
    #[serde(default, skip_serializing)]
    pub auto_approve_safe: bool,
    /// 终端可视化：`true` 时 `exec_ssh` 命令写入用户活动终端的 PTY（命令和输出
    /// 实时显示在 xterm）；`false` 时走独立 `channel.exec` 连接（输出只在 AI 面板）。
    /// 默认开启。
    #[serde(default = "default_true")]
    pub terminal_visualization: bool,
}

impl Default for SshAgentSettings {
    fn default() -> Self {
        Self {
            command_whitelist: default_command_whitelist(),
            run_mode: default_run_mode(),
            auto_approve_safe: false,
            terminal_visualization: true,
        }
    }
}

/// SQL 智能体配置（exec_sql 工具专用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlAgentSettings {
    /// SQL 执行模式：`"readonly"` | `"restricted"` | `"full"`。
    ///
    /// - `readonly`：只允许 SELECT/SHOW/EXPLAIN/DESCRIBE/DESC/WITH。
    /// - `restricted`：上述 + 允许 INSERT/UPDATE/DELETE/MERGE（DDL 仍需确认）。
    /// - `full`：允许一切（危险操作仍走 `is_dangerous` + 人工确认）。
    #[serde(default = "default_sql_mode")]
    pub sql_mode: String,
    /// 运行模式：`"manual"` 手动 / `"auto"` 自动（默认）/ `"whitelist"` 白名单运行。
    ///
    /// `whitelist` 模式下只读查询自动执行，其余弹确认；`auto` 模式全部自动执行
    /// （含危险 SQL，但 `sql_mode` 边界校验始终生效，不允许的语句仍被拒绝）。
    /// 字段缺失时先落空串，见 [`absent_run_mode`]。
    #[serde(default = "absent_run_mode")]
    pub run_mode: String,
    /// 旧字段（v0.1 时代的"只读查询自动放行"开关）。仅用于读取旧配置并迁移到
    /// [`Self::run_mode`]，序列化时跳过写出。
    #[serde(default = "default_sql_auto_approve_safe", skip_serializing)]
    pub auto_approve_safe: bool,
    /// 终端可视化：`true` 时 AI 执行的 SQL 及结构化结果回显到 SQL 控制台输出流
    /// （命令行模式），就像用户自己敲的一样；`false` 时结果只在 AI 面板。
    /// 与 SSH 智能体的 [`SshAgentSettings::terminal_visualization`] 独立设置。
    /// 默认开启。
    #[serde(default = "default_true")]
    pub terminal_visualization: bool,
}

impl Default for SqlAgentSettings {
    fn default() -> Self {
        Self {
            sql_mode: default_sql_mode(),
            run_mode: default_run_mode(),
            auto_approve_safe: default_sql_auto_approve_safe(),
            terminal_visualization: true,
        }
    }
}

/// 配置里没有 `sshAgent` 对象（v0.1 形态的旧文件）时使用：其余字段取默认值，
/// 但 `run_mode` 留空（= 缺失），交给 [`migrate_legacy_run_modes`] 按旧开关迁移。
fn pristine_ssh_agent() -> SshAgentSettings {
    SshAgentSettings {
        run_mode: absent_run_mode(),
        ..SshAgentSettings::default()
    }
}

/// 配置里没有 `sqlAgent` 对象时使用，语义同 [`pristine_ssh_agent`]。
fn pristine_sql_agent() -> SqlAgentSettings {
    SqlAgentSettings {
        run_mode: absent_run_mode(),
        ..SqlAgentSettings::default()
    }
}

/// AI 本地文件读写配置（read_file / write_file / list_files 工具）。
///
/// - 开关关闭时（默认）：文件工具不下发，AI 行为与之前完全一致。
/// - 开启后：AI 只能在两个助手各自的工作目录（沙箱）内读写文件，路径逃逸
///   （`..`、绝对路径、symlink）一律拒绝；读写自动执行，但**覆盖已有文件**
///   仍走危险确认（防数据被意外覆盖）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileAccessSettings {
    /// 是否启用本地文件读写工具。
    #[serde(default)]
    pub enabled: bool,
    /// 各助手域的工作目录：key = "ssh" | "db"，值为绝对路径。
    /// AI 只能访问该目录及其子目录内的文件。
    #[serde(default)]
    pub workspace_dirs: std::collections::HashMap<String, String>,
}

impl Default for FileAccessSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            workspace_dirs: std::collections::HashMap::new(),
        }
    }
}

fn default_sql_mode() -> String {
    "readonly".into()
}
fn default_sql_auto_approve_safe() -> bool {
    false
}

/// 把旧版（顶层 `command_whitelist` / `auto_approve_whitelist` / `terminal_visualization`）
/// 配置迁移到 [`AiSettings::ssh_agent`]。
///
/// 在 [`settings_load_inner`] 反序列化完成后调用一次。判定逻辑：仅当 `ssh_agent`
/// 对应字段仍缺失（`run_mode`）或仍是默认值（`command_whitelist`）、而旧字段有
/// 非默认值时执行迁移；迁移后清空旧字段，避免下次重复迁移（旧字段
/// `skip_serializing`，不会写出，但内存里清空以保持一致语义）。
pub fn migrate_legacy_ai(ai: &mut AiSettings) {
    // command_whitelist：旧字段非空、且 ssh_agent 仍是默认白名单时迁移。
    if !ai.command_whitelist.is_empty()
        && ai.ssh_agent.command_whitelist == default_command_whitelist()
    {
        ai.ssh_agent.command_whitelist = ai.command_whitelist.clone();
    }
    migrate_legacy_run_modes(ai);
    if ai.terminal_visualization && !ai.ssh_agent.terminal_visualization {
        ai.ssh_agent.terminal_visualization = true;
    }
    // 清空旧字段，避免下次重复迁移（旧字段已 skip_serializing，不会持久化）。
    ai.command_whitelist = Vec::new();
    ai.auto_approve_whitelist = false;
    ai.terminal_visualization = false;
}

/// 旧版「自动放行」开关 → 白名单运行模式，并把仍缺失的 `run_mode` 补成默认值。
///
/// 旧开关：
/// - 顶层 legacy 字段 auto_approve_whitelist（v0.1，SSH）；
/// - ssh_agent.auto_approve_safe / sql_agent.auto_approve_safe（v0.2 字段）。
///
/// 只在 `run_mode` **缺失**（空串，见 [`absent_run_mode`]）时迁移。旧开关只存在于
/// 还没被新版保存过的旧文件里（写盘走结构体序列化，`skip_serializing` 字段不落盘），
/// 文件保存一次之前每次加载都会重新迁移。用户显式选过的模式（含 manual / auto）
/// 必须原样保留，不能用「等于默认值」当"没改过"的判据——否则默认值一变，迁移
/// 结果就跟着漂移。
///
/// [`merge_settings_on_save`] 的合并结果也走这里：旧文件没有 `runMode` 键、且本实例
/// 没改过它时，合并会沿用磁盘（无此键）。写盘的就是这个结构体，这里落下什么值
/// 磁盘上就是什么值、旧开关随之清除——不迁移的话，旧用户的「白名单运行」会在
/// 第一次保存时被改写成默认的 auto。
fn migrate_legacy_run_modes(ai: &mut AiSettings) {
    if ai.auto_approve_whitelist && ai.ssh_agent.run_mode.is_empty() {
        ai.ssh_agent.run_mode = RUN_MODE_WHITELIST.into();
    }
    if ai.ssh_agent.auto_approve_safe && ai.ssh_agent.run_mode.is_empty() {
        ai.ssh_agent.run_mode = RUN_MODE_WHITELIST.into();
    }
    if ai.sql_agent.auto_approve_safe && ai.sql_agent.run_mode.is_empty() {
        ai.sql_agent.run_mode = RUN_MODE_WHITELIST.into();
    }
    // 迁移判定完成后，仍缺失的补成默认值：之后消费方拿到的恒为具体模式。
    if ai.ssh_agent.run_mode.is_empty() {
        ai.ssh_agent.run_mode = default_run_mode();
    }
    if ai.sql_agent.run_mode.is_empty() {
        ai.sql_agent.run_mode = default_run_mode();
    }
}

/// `exec_ssh` 的内置默认命令白名单。
///
/// 这是**安全边界**，不是"常用命令清单"：白名单模式下命中即免确认执行，
/// 所以只放"写不了文件、执行不了任意命令、不接管终端"的形态。
///
/// 明确不收的命令（每一条都曾被默认表放行过，2026-11-25 审查 A2）：
/// - `find`：`-delete` 删文件、`-exec` 执行任意命令；
/// - `awk`：`BEGIN{system("…")}` 可执行任意命令；
/// - `sort`：`-o` 写文件；
/// - `ip` / `ifconfig`：`link set … down` 断网；`ip` 只放只读子命令形态；
/// - `mount`：`-o remount,rw` 改挂载；`date`：`-s` 改系统时间；
/// - `hostname`：可改主机名；`env` / `printenv`：`env CMD` 可执行任意命令；
/// - `journalctl`：`--vacuum-*` 会删日志；
/// - `top` / `htop` / `less`：交互式，会接管共享终端（终端可视化默认开启）；
/// - `sed`：`-i` 静默改写文件（后端历来的决定，前端"恢复默认"曾把它写回）。
///
/// 2026-11-26 复查：
/// - `uniq`：带两个文件参数时把结果写到第二个（`uniq in out`），与 `sort -o` 同类；
/// - `ss`：`-K` / `--kill` 会终止连接。默认表保留 `ss`（只读用法很常见），写操作
///   由 [`crate::ai::tools::is_dangerous`] 拦截，任何模式下都要确认。
///
/// 敏感路径（`.ssh/`、`/etc/shadow`、云凭据等）由
/// [`crate::ai::tools::is_whitelisted`] 统一拦截，与具体命令无关。
pub(crate) fn default_command_whitelist() -> Vec<String> {
    [
        // 系统状态（纯输出）
        "df", "du", "free", "uptime", "uname", "id", "who", "w", "pwd",
        // 进程 / 负载
        "ps",
        // 文件查看：读敏感路径由 is_whitelisted 统一拒绝
        "ls", "cat", "head", "tail", "stat", "file", "wc",
        // 文本过滤（不含 sed / awk / sort）
        "grep", "egrep", "fgrep",
        // 网络查看
        "netstat", "ss",
        // ip：只放只读子命令（`ip link set` / `ip addr add` 会改网络）
        "ip addr show", "ip link show", "ip route show", "ip -br addr", "ip -br link",
        "ping", "traceroute", "nslookup", "dig", "host",
        // 服务状态（只读子命令）
        "systemctl status", "systemctl list-units", "systemctl list-unit-files",
        // 磁盘 / 文件系统（fdisk 只放 -l 列表形态）
        "lsof", "lsblk", "fdisk -l",
        // 容器查看（只读子命令）
        "docker ps", "docker images", "docker logs", "docker inspect", "docker stats",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// 旧版内置默认白名单里"可写 / 可执行 / 交互式"的条目。
///
/// 这些条目曾是内置默认值——用户即使没主动添加也会出现在表里，而白名单命中
/// 即免确认执行，`find -delete`、`awk 'BEGIN{system(…)}'`、`ip link set … down`、
/// `mount -o remount` 都能借它绕过确认。加载时统一移除（见
/// [`migrate_unsafe_whitelist`]）；确实需要的用户可在设置页改成带参数的窄前缀
/// （如 `find /var/log -name`）重新加入。
///
/// `sed` 是旧版前端"恢复默认"按钮写入的条目（后端默认表从未包含它）；
/// `uniq` 曾是内置默认值，2026-11-26 起移出（带两个文件参数时会写文件）。
const UNSAFE_LEGACY_WHITELIST: &[&str] = &[
    "hostname",
    "date",
    "top",
    "htop",
    "less",
    "sort",
    "find",
    "env",
    "printenv",
    "awk",
    "ifconfig",
    "journalctl",
    "mount",
    "ip",
    "sed",
    "uniq",
];

/// 从存量配置里移除旧版默认白名单中的不安全条目。
///
/// 只删本表列出的**历史默认值**，用户自己添加的其它条目原样保留。返回被移除
/// 的条目（调用方记日志，便于用户知道设置被调整过）。
pub fn migrate_unsafe_whitelist(ai: &mut AiSettings) -> Vec<String> {
    let mut removed = Vec::new();
    ai.ssh_agent.command_whitelist.retain(|entry| {
        let is_unsafe = UNSAFE_LEGACY_WHITELIST
            .iter()
            .any(|u| entry.trim().eq_ignore_ascii_case(u));
        if is_unsafe {
            removed.push(entry.clone());
        }
        !is_unsafe
    });
    removed
}

impl AiSettings {
    /// 返回当前激活的 provider 配置；若未设置则取列表第一个。
    pub fn active_provider(&self) -> Option<ProviderConfig> {
        if let Some(active) = &self.active {
            if let Some(p) = self.providers.iter().find(|p| match_active(p, active)) {
                return Some(p.clone());
            }
        }
        self.providers.first().cloned()
    }
}

fn match_active(p: &ProviderConfig, active: &str) -> bool {
    // active 形如 "kind:model"，如 "openai:gpt-4o"。
    let key = format!("{}:{}", p.kind.as_str(), p.model);
    key == active
}

impl ProviderConfig {
    /// 返回该 provider 在设置中的唯一标识 "kind:model"。
    pub fn settings_key(&self) -> String {
        format!("{}:{}", self.kind.as_str(), self.model)
    }
}

/// 全局设置根。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default)]
    pub terminal: TerminalSettings,
    #[serde(default)]
    pub ai: AiSettings,
    /// 快捷命令 / 快捷键设置。
    #[serde(default = "default_shortcuts")]
    pub shortcuts: ShortcutSettings,
    /// 是否首次启动（已保存后置 false）。
    #[serde(default)]
    pub first_run: bool,
    /// 会话侧栏宽度（px）。拖拽调整后持久化；老配置缺失时按 240（前端兜底）。
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: f32,
    /// 会话侧栏是否收起（收起后仅剩窄条展开按钮）。默认 false（展开）。
    #[serde(default)]
    pub sidebar_collapsed: bool,
    /// 最近成功连接的会话 id（最近的在前，最多保留 10 个）。
    #[serde(default)]
    pub recent_session_ids: Vec<String>,
    /// 是否启用锁定功能（导航栏显示「锁定」按钮）。默认 true。
    ///
    /// 仅控制锁定按钮显隐；无论开关如何，应用重启后保险库都要求重新解锁
    /// （主密钥只存进程内存）。
    #[serde(default = "default_vault_lock_enabled")]
    pub vault_lock_enabled: bool,
    /// 点击窗口关闭按钮时最小化到托盘（不退出程序）。
    ///
    /// 开启时托盘图标常驻，窗口隐藏后连接/页面状态全部保留；真正退出走托盘
    /// 菜单「退出 X-Term」（有活动会话时仍会确认）。关闭时不创建托盘图标，
    /// 关闭窗口回到原有行为（有活动会话时确认后退出）。默认 true。
    #[serde(default = "default_close_to_tray")]
    pub close_to_tray: bool,
    /// Git 配置同步（仓库地址等非机密项；令牌与同步口令另存，见 commands::config_sync）。
    #[serde(default)]
    pub config_sync: ConfigSyncSettings,
    /// 日志审计（记录哪些类型的操作、保留多久；见 [`crate::audit`]）。
    #[serde(default)]
    pub audit: AuditSettings,
}

/// `Default` 与各字段的 serde 默认值保持一致。
///
/// `settings.json` 不存在时直接返回 `Settings::default()`（见
/// [`json_store::read_json_or_default`](crate::storage::json_store::read_json_or_default)），
/// 若沿用 derive 的零值默认，首启会与应用内声明的默认值不一致（如锁定功能
/// 被意外关闭、快捷命令为空、关闭到托盘失效）。
impl Default for Settings {
    fn default() -> Self {
        Self {
            terminal: TerminalSettings::default(),
            ai: AiSettings::default(),
            shortcuts: default_shortcuts(),
            first_run: false,
            sidebar_width: default_sidebar_width(),
            sidebar_collapsed: false,
            recent_session_ids: Vec::new(),
            vault_lock_enabled: default_vault_lock_enabled(),
            close_to_tray: default_close_to_tray(),
            config_sync: ConfigSyncSettings::default(),
            audit: AuditSettings::default(),
        }
    }
}

/// 日志审计设置（随 settings.json 保存）。
///
/// 审计记录写入 SQLite 的 `audit_events` 表，只在本机留存：不进加密备份，
/// 也不随配置同步。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditSettings {
    /// 审计总开关。关闭后所有分类都不再记录（已有记录保留）。
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 记录 AI 助手的工具调用（exec_ssh / exec_sql / 文件读写 / 桌面操作）。
    #[serde(default = "default_true")]
    pub ai_tool: bool,
    /// 记录外部客户端经 MCP 服务端发起的调用。
    #[serde(default = "default_true")]
    pub mcp: bool,
    /// 记录在终端里执行的命令。
    #[serde(default = "default_true")]
    pub terminal: bool,
    /// 记录 SQL 控制台里执行的语句。
    #[serde(default = "default_true")]
    pub sql: bool,
    /// 记录安全相关事件（保险库、凭据、连接、传输、备份、设置变更）。
    #[serde(default = "default_true")]
    pub security: bool,
    /// 记录保留天数，超过的记录在应用启动后首次写审计时清理；0 = 永不清理。
    #[serde(default = "default_audit_retention_days")]
    pub retention_days: u32,
}

impl AuditSettings {
    /// 某个分类当前是否记录。分类名即 `audit_events.category` 的取值。
    pub fn category_enabled(&self, category: &str) -> bool {
        self.enabled
            && match category {
                "ai_tool" => self.ai_tool,
                "mcp" => self.mcp,
                "terminal" => self.terminal,
                "sql" => self.sql,
                "security" => self.security,
                // 未知分类一律不记：避免新增调用点时漏加开关就把数据写进去。
                _ => false,
            }
    }
}

/// `Default` 与各字段的 serde 默认值保持一致（见 [`Settings`] 的同名说明）。
impl Default for AuditSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            ai_tool: true,
            mcp: true,
            terminal: true,
            sql: true,
            security: true,
            retention_days: default_audit_retention_days(),
        }
    }
}

fn default_audit_retention_days() -> u32 {
    180
}

/// Git 配置同步设置（随 settings.json 保存）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigSyncSettings {
    /// Git 仓库地址（https:// 、ssh:// 或 git@ 形式）。空 = 未配置。
    #[serde(default)]
    pub repo_url: String,
    /// 分支名，空 = `main`。
    #[serde(default)]
    pub branch: String,
    /// HTTPS 鉴权方式：`token`（访问令牌）/ `none`（公开仓库或凭据由系统 git 提供）；
    /// SSH 地址忽略此项（使用系统 ssh 密钥 / agent）。
    #[serde(default)]
    pub auth_type: String,
    /// 提交作者名，空 = `X-Term`。
    #[serde(default)]
    pub git_name: String,
    /// 提交作者邮箱，空 = `x-term@localhost`。
    #[serde(default)]
    pub git_email: String,
    /// 本机名称（出现在提交信息里，便于分辨是哪台设备同步的）。空 = 主机名。
    #[serde(default)]
    pub device_name: String,
    /// 自动同步间隔（分钟），0 = 关闭。
    #[serde(default)]
    pub auto_sync_minutes: u32,
}

/// `Default` 与各字段的 serde 默认值保持一致（见 [`Settings`] 的同名说明）。
impl Default for ConfigSyncSettings {
    fn default() -> Self {
        Self {
            repo_url: String::new(),
            branch: String::new(),
            auth_type: "token".into(),
            git_name: String::new(),
            git_email: String::new(),
            device_name: String::new(),
            auto_sync_minutes: 0,
        }
    }
}

fn default_sidebar_width() -> f32 {
    240.0
}

fn default_vault_lock_enabled() -> bool {
    true
}

fn default_close_to_tray() -> bool {
    true
}

/// 内置默认快捷命令（首次启动时填充，给用户一个起步样例）。
fn default_shortcuts() -> ShortcutSettings {
    ShortcutSettings {
        commands: vec![
            ShortcutCommand {
                id: "sc-default-ls".into(),
                label: "ls -la".into(),
                command: "ls -la".into(),
                shortcut: Some("Ctrl+1".into()),
                group: None,
            },
            ShortcutCommand {
                id: "sc-default-tail".into(),
                label: "tail 日志".into(),
                command: "tail -f /var/log/syslog".into(),
                shortcut: Some("Ctrl+2".into()),
                group: None,
            },
            ShortcutCommand {
                id: "sc-default-disk".into(),
                label: "磁盘".into(),
                command: "df -h".into(),
                shortcut: Some("Ctrl+3".into()),
                group: None,
            },
            ShortcutCommand {
                id: "sc-default-process".into(),
                label: "进程".into(),
                command: "ps aux --sort=-%cpu | head -20".into(),
                shortcut: None,
                group: None,
            },
        ],
        groups: vec![],
        app: default_app_shortcuts(),
        expanded: false,
    }
}

pub const SETTINGS_FILENAME: &str = "settings.json";

/// 内部读取设置（命令实现共享）。
///
/// 首次从磁盘读取（含 [`migrate_legacy_ai`] 迁移）后写入 [`AppState::settings_cache`]，
/// 后续命中缓存直接返回——终端/SFTP/隧道/AI 每次建连都读设置，避免重复读盘。
/// `settings_save` 保存后通过 [`settings_invalidate_cache`] 失效缓存。
pub fn settings_load_inner(state: &AppState) -> AppResult<Settings> {
    if let Some(cached) = state.settings_cache.read().clone() {
        return Ok(cached);
    }
    let path = state.settings_path.as_path().join(SETTINGS_FILENAME);
    let mut settings = json_store::read_json_or_default::<Settings>(&path)?;
    normalize_loaded_settings(&mut settings);
    *state.settings_cache.write() = Some(settings.clone());
    Ok(settings)
}

/// 读取后的统一迁移/收敛：旧字段迁移 + 不安全默认白名单清理。
///
/// 两个入口共用（缓存加载与"绕过缓存的磁盘读取"），保证不论从哪条路读到，
/// 存量配置都会被收敛到同一形态。
pub(crate) fn normalize_loaded_settings(settings: &mut Settings) {
    migrate_legacy_ai(&mut settings.ai);
    // 旧版内置默认白名单里的可写/可执行条目（find -delete、awk system() 等）
    // 不允许继续免确认执行，加载时统一剔除。只影响历史默认值，用户自加条目保留。
    let removed = migrate_unsafe_whitelist(&mut settings.ai);
    if !removed.is_empty() {
        log::info!(
            "[settings] 已从 SSH 命令白名单移除不安全的内置默认条目: {}",
            removed.join("、")
        );
    }
}

/// 从磁盘读取当前设置（**绕过**内存缓存）。
///
/// 用于"读-改-写"型命令（加白名单、设置工作目录等）：必须基于磁盘最新内容
/// 修改，否则会把启动时的旧副本整份写回，覆盖另一实例刚做的修改。
pub fn settings_load_from_disk(state: &AppState) -> AppResult<Settings> {
    let path = state.settings_path.as_path().join(SETTINGS_FILENAME);
    match json_store::read_json::<Settings>(&path) {
        Ok(mut settings) => {
            normalize_loaded_settings(&mut settings);
            Ok(settings)
        }
        // 文件不存在/损坏：回退到缓存/默认值（与 read_json_or_default 的容错一致）。
        Err(_) => settings_load_inner(state),
    }
}

/// 记录设置基线（前端加载或备份导入后调用），供 [`merge_settings_on_save`] 合并。
pub fn settings_mark_base(state: &AppState, settings: &Settings) {
    match serde_json::to_value(settings) {
        Ok(v) => *state.settings_base.write() = Some(v),
        Err(e) => log::warn!("[settings] 记录设置基线失败: {e}"),
    }
}

/// 保存前把"本次提交"与磁盘上的最新内容做三方合并。
///
/// 背景（2026-11-25 审查 A5）：应用支持多开，`settings_save` 是整份覆盖写，
/// 而前端副本是启动时加载的——A 实例改了设置、B 实例随手连一台机器触发一次
/// 全量保存，A 的修改就被整份冲掉。
///
/// 这里以"前端内存副本的基线"为参照：本实例没动过的字段沿用磁盘（保留另一
/// 实例的修改），本实例改过的字段以本实例为准。基线由 [`settings_mark_base`]
/// 在加载/保存（前端已回灌合并结果）/备份导入时推进，始终与前端同一份值。
pub fn merge_settings_on_save(
    state: &AppState,
    submitted: &Settings,
) -> Settings {
    let mine = match serde_json::to_value(submitted) {
        Ok(v) => v,
        Err(e) => {
            log::warn!("[settings] 序列化待保存设置失败，按原样保存: {e}");
            return submitted.clone();
        }
    };
    let Some(base) = state.settings_base.read().clone() else {
        // 没有基线（本进程还没给前端加载过设置）：维持整份覆盖。
        return submitted.clone();
    };
    let path = state.settings_path.as_path().join(SETTINGS_FILENAME);
    let disk = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
    let Some(disk) = disk else {
        return submitted.clone();
    };
    let merged = json_store::merge_three_way(&base, &mine, &disk);
    match serde_json::from_value::<Settings>(merged) {
        Ok(mut s) => {
            // 合并结果可能缺 runMode：旧文件从没写过该项、且本实例没改过它时，
            // 合并沿用磁盘（无此键）。写盘的就是这个结构体，缺失不能直接漏出去——
            // 旧开关要先迁移成白名单，否则旧用户保存一次后就被改写成默认的 auto。
            // 只收敛运行模式，其余字段保持合并原样。
            migrate_legacy_run_modes(&mut s.ai);
            s
        }
        Err(e) => {
            log::warn!("[settings] 三方合并结果解析失败，按提交内容保存: {e}");
            submitted.clone()
        }
    }
}

/// 失效设置缓存（`settings_save` 成功写盘后调用，下次读取重新落盘）。
pub fn settings_invalidate_cache(state: &AppState) {
    *state.settings_cache.write() = None;
}

// ===========================================================================
// 应用级配置（app.json）：更新源等非用户日常编辑的运行时配置
// ===========================================================================

/// 应用级配置文件名（位于应用数据目录下）。
pub const APP_CONFIG_FILENAME: &str = "app.json";

/// 自更新相关配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateConfig {
    /// 更新清单（update.json）地址，指向自建服务器。为空则检查更新时报错提示配置。
    #[serde(default)]
    pub manifest_url: String,
}

/// 默认更新源：TOS 对象存储托管的更新清单。
impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            manifest_url: "https://qf99.tos-cn-beijing.volces.com/x-term/update.json".into(),
        }
    }
}

/// 应用级配置（区别于用户设置 settings.json，存放更新源等运行期配置）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default)]
    pub update: UpdateConfig,
}

/// 读取应用级配置；文件缺失时返回全默认值。
pub fn app_config_load_inner(path: &std::path::Path) -> AppResult<AppConfig> {
    json_store::read_json_or_default::<AppConfig>(path)
}

/// 写入应用级配置。
pub fn app_config_save_inner(path: &std::path::Path, config: &AppConfig) -> AppResult<()> {
    json_store::write_json(path, config)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 按「反序列化 → 迁移」的真实加载口径解析一份 `ai` 配置。
    fn load(v: serde_json::Value) -> AiSettings {
        let mut ai: AiSettings = serde_json::from_value(v).unwrap();
        migrate_legacy_ai(&mut ai);
        ai
    }

    #[test]
    fn run_mode_defaults_to_auto() {
        assert_eq!(SshAgentSettings::default().run_mode, RUN_MODE_AUTO);
        assert_eq!(SqlAgentSettings::default().run_mode, RUN_MODE_AUTO);
        // `ai` 段为空对象 / 两个智能体对象都没有：都落到默认值。
        for v in [serde_json::json!({}), serde_json::json!({ "sshAgent": {}, "sqlAgent": {} })] {
            let ai = load(v);
            assert_eq!(ai.ssh_agent.run_mode, RUN_MODE_AUTO);
            assert_eq!(ai.sql_agent.run_mode, RUN_MODE_AUTO);
        }
        let ai = AiSettings::default();
        assert_eq!(ai.ssh_agent.run_mode, RUN_MODE_AUTO);
        assert_eq!(ai.sql_agent.run_mode, RUN_MODE_AUTO);
    }

    /// 旧文件只写了白名单 / SQL 模式、没有 runMode：补默认值，其余字段原样保留。
    #[test]
    fn missing_run_mode_field_fills_default() {
        let ai = load(serde_json::json!({
            "sshAgent": { "commandWhitelist": ["df"] },
            "sqlAgent": { "sqlMode": "full" },
        }));
        assert_eq!(ai.ssh_agent.run_mode, RUN_MODE_AUTO);
        assert_eq!(ai.ssh_agent.command_whitelist, vec!["df".to_string()]);
        assert_eq!(ai.sql_agent.run_mode, RUN_MODE_AUTO);
        assert_eq!(ai.sql_agent.sql_mode, "full");
    }

    /// 旧版「自动放行」开关 → 白名单运行：v0.1 顶层开关（没有 sshAgent 对象）与
    /// v0.2 的 autoApproveSafe（有对象、没有 runMode）两种形态。迁移结果不能随默认值
    /// 变化而漂移。
    #[test]
    fn legacy_auto_approve_migrates_to_whitelist() {
        let ai = load(serde_json::json!({ "autoApproveWhitelist": true }));
        assert_eq!(ai.ssh_agent.run_mode, RUN_MODE_WHITELIST);
        assert_eq!(ai.sql_agent.run_mode, RUN_MODE_AUTO);

        let ai = load(serde_json::json!({
            "sshAgent": { "autoApproveSafe": true },
            "sqlAgent": { "autoApproveSafe": true },
        }));
        assert_eq!(ai.ssh_agent.run_mode, RUN_MODE_WHITELIST);
        assert_eq!(ai.sql_agent.run_mode, RUN_MODE_WHITELIST);
    }

    /// 迁移只认「字段缺失」：手改配置让旧开关与显式 runMode 共存时，显式值必须
    /// 原样保留，不能被迁移改写。
    #[test]
    fn legacy_flag_never_overrides_explicit_run_mode() {
        for mode in [RUN_MODE_MANUAL, RUN_MODE_AUTO, RUN_MODE_WHITELIST] {
            let ai = load(serde_json::json!({
                "autoApproveWhitelist": true,
                "sshAgent": { "autoApproveSafe": true, "runMode": mode },
                "sqlAgent": { "autoApproveSafe": true, "runMode": mode },
            }));
            assert_eq!(ai.ssh_agent.run_mode, mode);
            assert_eq!(ai.sql_agent.run_mode, mode);
        }
    }

    /// 显式保存的运行模式（含手动）不会被默认值覆盖；未知字符串原样保留，由执行
    /// 侧按 manual 处理。
    #[test]
    fn explicit_run_mode_is_preserved() {
        let ai = load(serde_json::json!({
            "sshAgent": { "runMode": "manual" },
            "sqlAgent": { "runMode": "bogus" },
        }));
        assert_eq!(ai.ssh_agent.run_mode, RUN_MODE_MANUAL);
        assert_eq!(ai.sql_agent.run_mode, "bogus");
    }

    /// 迁移之后 runMode 恒为具体模式，写盘不会出现空串。
    #[test]
    fn migrated_run_mode_is_never_empty() {
        for v in [
            serde_json::json!({}),
            serde_json::json!({ "autoApproveWhitelist": true }),
            serde_json::json!({ "sshAgent": { "runMode": "manual" } }),
        ] {
            let out = serde_json::to_value(load(v)).unwrap();
            for agent in ["sshAgent", "sqlAgent"] {
                let mode = out[agent]["runMode"].as_str().unwrap();
                assert!(!mode.is_empty(), "{agent}.runMode 不应为空");
            }
        }
    }

    /// 旧用户升级后第一次保存：三方合并会沿用磁盘（没有 runMode 键），合并结果
    /// 必须再走一次迁移，否则旧开关会在这一步被放宽成默认的 auto。
    #[test]
    fn merged_result_without_run_mode_keeps_legacy_migration() {
        let disk_ai = serde_json::json!({
            "autoApproveWhitelist": true,
            "sshAgent": { "autoApproveSafe": true },
            "sqlAgent": { "autoApproveSafe": true },
        });
        // 基线 = 前端副本 = 加载时迁移后的结果。
        let st = Settings {
            ai: load(disk_ai.clone()),
            ..Settings::default()
        };
        let base = serde_json::to_value(&st).unwrap();
        assert_eq!(base["ai"]["sshAgent"]["runMode"], RUN_MODE_WHITELIST);
        // 用户改了别的设置。
        let mut mine = base.clone();
        mine["ai"]["active"] = serde_json::json!("openai:gpt-4o");
        let disk = serde_json::json!({ "ai": disk_ai });
        let merged = json_store::merge_three_way(&base, &mine, &disk);
        assert!(
            merged["ai"]["sshAgent"].get("runMode").is_none(),
            "合并应沿用磁盘：没有 runMode 键"
        );
        let mut s: Settings = serde_json::from_value(merged).unwrap();
        migrate_legacy_run_modes(&mut s.ai);
        assert_eq!(s.ai.ssh_agent.run_mode, RUN_MODE_WHITELIST);
        assert_eq!(s.ai.sql_agent.run_mode, RUN_MODE_WHITELIST);
    }
}
