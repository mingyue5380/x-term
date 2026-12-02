// 与后端 Rust 结构对应的 TypeScript 类型。

import type { SplitNode } from "@/utils/splitLayout";

export enum AuthType {
  Password = "Password",
  PrivateKey = "PrivateKey",
}

/** 会话协议。 */
export type Protocol = "ssh" | "telnet" | "rdp" | "vnc" | "local";
export interface Session {
  id: string;
  name: string;
  groupId: string | null;
  host: string;
  port: number;
  username: string;
  authType: AuthType;
  credentialId: string | null;
  keyPath: string | null;
  jumpSessionId: string | null;
  startupScript: string | null;
  tags: string | null;
  color: string | null;
  sortOrder: number;
  createdAt: string;
  updatedAt: string;
  /** 协议：ssh/telnet/rdp/vnc，默认 ssh。 */
  protocol: Protocol;
}

/**
 * 分屏窗格快照（[`TabSnapshot`] 的成员）。只带跨窗口重建窗格需要的状态；
 * 连接中/重连中的窗格不允许离开窗口，所以这里没有 connecting/reconnecting。
 */
export interface PaneSnapshot {
  /** 稳定窗格 id（保留原值：终端页签的 DOM key 与实例引用表按它索引）。 */
  id: string;
  /** 窗格所属的会话配置（合并过其它页签的页签里，各窗格可能属于不同会话）。 */
  session: Session;
  /** 后端终端实例 id；空串 = 连接失败未建立。 */
  instanceId: string;
  /** 最近一次错误（连接/重连失败原因）。 */
  error: string | null;
  disconnected: boolean;
  /** 用户已手动关闭断开覆盖层。 */
  overlayDismissed: boolean;
}

/**
 * 页签快照：把终端页签拖到另一个窗口时，经后端原样中转（后端不解析其结构）
 * 交给目标窗口重建。终端连接在后端，不在快照里——目标窗口按 instanceId 重新
 * attach 即可接上同一条连接。
 */
export interface TabSnapshot {
  id: string;
  /** 页签类型：终端 / 服务器监控 / 文件树。后两种没有窗格，目标窗口重建后由面板自建连接。 */
  kind: "terminal" | "monitor" | "files";
  /** 页签的主会话配置。 */
  session: Session;
  /** 右键菜单「重命名」设置的标题；null = 默认标题。 */
  customTitle: string | null;
  /** 终端页签的窗格列表（监控页签没有）。 */
  panes?: PaneSnapshot[];
  /** 页签内的窗格分屏布局树。 */
  layout?: SplitNode;
  activePaneId?: string;
  /** 最大化（聚焦展示）中的窗格 id。 */
  zoomedPaneId?: string | null;
}

export interface Group {
  id: string;
  name: string;
  parentId: string | null;
  sortOrder: number;
  createdAt: string;
}

export interface FileEntry {
  name: string;
  isDir: boolean;
  size: number;
  modified: string | null;
}

export interface FileMeta {
  size: number;
  isDir: boolean;
  modified: string | null;
}

export enum TunnelKind {
  Local = "Local",
  Remote = "Remote",
  Dynamic = "Dynamic",
}

export interface ForwardRule {
  id: string;
  name: string;
  sessionId: string;
  kind: string;
  localHost: string;
  localPort: number;
  remoteHost: string;
  remotePort: number;
  autoStart: boolean;
  createdAt: string;
}

export enum ProviderKind {
  OpenAi = "openai",
  DeepSeek = "deepseek",
  Zhipu = "zhipu",
  Ollama = "ollama",
  OpenAiCompatible = "openai_compatible",
}

/** 模型参数默认值（与后端 provider.rs 的 serde default 保持一致）。 */
export const PROVIDER_DEFAULTS = {
  maxOutput: 16000,
  contextWindow: 184000,
  maxToolCalls: 200,
  temperature: null,
  connectTimeoutSecs: 15,
  readTimeoutSecs: 300,
  multimodal: false,
} as const;

export interface ProviderConfig {
  kind: ProviderKind;
  baseUrl: string;
  apiKey: string;
  model: string;
  /** 单次请求最大输出 tokens（请求体 max_tokens）。 */
  maxOutput: number;
  /** 上下文窗口大小（tokens），超出部分的历史消息发送前被裁剪。 */
  contextWindow: number;
  /** 智能体模式最大工具调用数。 */
  maxToolCalls: number;
  /** 采样温度；null 表示不发送，由服务端默认。 */
  temperature: number | null;
  /** 建连超时（秒）；0 表示使用默认值。 */
  connectTimeoutSecs: number;
  /** 读取（流式响应）超时（秒）；0 表示使用默认值。长思考模型需调大。 */
  readTimeoutSecs: number;
  /** 是否支持多模态（图片输入）。开启后终端助手 / 数据库助手可附带图片。 */
  multimodal: boolean;
}

export interface TerminalSettings {
  theme: string;
  /** 终端配色方案 id（utils/terminalThemes 预设）；未配置时按 theme 明暗回退默认。 */
  colorScheme: string;
  fontFamily: string;
  fontSize: number;
  lineHeight: number;
  scrollback: number;
  copyOnSelect: boolean;
  /** 右键直接粘贴（PuTTY 风格）；关闭时右键弹出上下文菜单。 */
  rightClickPaste: boolean;
  enableWebgl: boolean;
  /** SSH 空闲断开时间（分钟），0 = 永不自动断开。 */
  sshIdleTimeoutMinutes: number;
  /** SSH 保活间隔（秒），0 = 不发送保活包。 */
  sshKeepaliveSecs: number;
  /** SSH 连接超时时间（秒），0 = 永不超时。 */
  sshConnectTimeoutSecs: number;
  /** 本地终端默认 Shell："cmd" | "powershell" | "git-bash"。 */
  localShell: string;
  /** 桌面客户端选择（VNC / RDP 各自独立：程序内嵌或系统客户端）。 */
  desktopClients: DesktopClients;
  /** 内嵌 RDP 是否校验服务器证书（严格模式，系统信任根；默认 false 与官方一致）。 */
  rdpVerifyCert: boolean;
  /**
   * 默认下载目录（终端 sz / SFTP / 对象存储下载共用）。空 = 每次下载弹保存
   * 对话框；非空 = 直接落盘到该目录（同名文件自动加 " (n)" 后缀），可在标题栏
   * 的下载列表中查看记录。
   */
  downloadDir: string;
  /** 终端智能补全：输入时按历史命令 + 快捷命令给出建议弹窗。 */
  suggestHistory: boolean;
  /** 智能补全附带 AI 建议项（占位显示，方向键选中才真正调用模型）。 */
  suggestAi: boolean;
  /** 安全粘贴：多行 / 危险内容粘贴前弹确认。 */
  pasteConfirm: boolean;
  /** 终端输出日志落盘（logs/ 目录，"可打印文本"模式）。对新会话生效。 */
  outputLog: boolean;
  /**
   * 终端字符编码（远端服务器 locale，如 "gbk"；默认 "utf-8" 不转码）。
   * 输出方向前端流式解码，输入方向 terminal_write 转换；对已打开终端实时生效。
   */
  encoding: string;
}

/** 桌面客户端模式："app" 程序内嵌 / "system" 系统客户端。 */
export type DesktopClientMode = "app" | "system";

/** 桌面客户端模式选项（设置页下拉用，与后端 config.rs 常量保持一致）。 */
export const DESKTOP_CLIENT_MODE_OPTIONS: {
  value: DesktopClientMode;
  label: string;
  desc: string;
}[] = [
  {
    value: "app",
    label: "程序内嵌",
    desc: "在终端页标签页内打开，无需安装客户端",
  },
  {
    value: "system",
    label: "系统客户端",
    desc: "RDP 用 mstsc，VNC 用 vncviewer",
  },
];

/** 桌面客户端选择（VNC / RDP 各自独立）。 */
export interface DesktopClients {
  /** VNC 客户端模式："app"（程序内嵌 noVNC）| "system"（系统 vncviewer）。 */
  vnc: DesktopClientMode;
  /** RDP 客户端模式："app"（程序内嵌 IronRDP）| "system"（系统 mstsc）。 */
  rdp: DesktopClientMode;
}

/** 工具运行模式（SSH / SQL 智能体各自独立设置）。 */
export type ToolRunMode = "manual" | "auto" | "whitelist";

/** 运行模式选项（设置页下拉用，与后端 config.rs 常量保持一致）。 */
export const RUN_MODE_OPTIONS: { value: ToolRunMode; label: string; desc: string }[] = [
  {
    value: "manual",
    label: "手动运行",
    desc: "所有工具调用都弹确认，批准后才执行",
  },
  {
    value: "auto",
    label: "自动运行",
    desc: "所有工具调用自动执行（含危险操作），不弹确认",
  },
  {
    value: "whitelist",
    label: "白名单运行",
    desc: "白名单内（SSH 命令白名单 / SQL 只读查询）自动执行，其余确认",
  },
];

/** SSH 智能体配置（exec_ssh 工具）。 */
export interface SshAgentSettings {
  /** exec_ssh 命令白名单（命令前缀）。命中→绿色卡片；whitelist 模式下自动放行。 */
  commandWhitelist: string[];
  /** 运行模式：manual 手动 / auto 自动 / whitelist 白名单运行。 */
  runMode: ToolRunMode;
  /** 终端可视化：true 时 exec_ssh 写入活动终端 PTY，命令实时显示。 */
  terminalVisualization: boolean;
}

/** SQL 执行模式。 */
export type SqlExecMode = "readonly" | "restricted" | "full";

/** SQL 智能体配置（exec_sql 工具）。 */
export interface SqlAgentSettings {
  /** SQL 执行模式：readonly 只读 / restricted 允许 DML / full 允许一切。 */
  sqlMode: SqlExecMode;
  /** 运行模式：manual 手动 / auto 自动 / whitelist 白名单运行（只读查询自动放行）。 */
  runMode: ToolRunMode;
  /** 终端可视化：true 时 AI 执行的 SQL 及结果回显到 SQL 控制台（命令行模式）。
   *  与 SSH 智能体的 terminalVisualization 独立设置。 */
  terminalVisualization: boolean;
}

/** AI 本地文件读写配置（read_file / write_file / list_files 工具）。 */
export interface FileAccessSettings {
  /** 是否启用本地文件读写。关闭时 AI 行为与之前完全一致。 */
  enabled: boolean;
  /** 各助手域的工作目录：key = "ssh" | "db"，值为绝对路径。 */
  workspaceDirs: Record<string, string>;
}

/** 技能所属的助手域："ssh"（终端）| "db"（数据库）| "desktop"（桌面）。 */
export type SkillDomain = "ssh" | "db" | "desktop";

/** 一条可复用 skill（由历史对话总结生成，注入对应 domain 的 system prompt）。 */
export interface SkillConfig {
  id: string;
  title: string;
  /** skill 内容（直接作为系统提示词片段注入）。 */
  content: string;
  /** 所属助手域。 */
  domain: SkillDomain;
  enabled: boolean;
}

/** 扫描到的一个本地技能（Agent Skills 格式：`<技能>/SKILL.md`）。所有助手域共用。 */
export interface LocalSkillInfo {
  /** 技能名（frontmatter 的 name，缺失时为目录名）；load_skill 的 name 用它。 */
  name: string;
  /** frontmatter 的 description（已折成单行）。 */
  description: string;
  /** 技能目录相对技能根目录的路径（`/` 分隔；根目录本身是技能时为空）。 */
  relDir: string;
  /** 主文件名（通常 SKILL.md）。 */
  entry: string;
}

/** 本地技能目录的一次扫描结果。 */
export interface LocalSkillScan {
  /** 实际扫描的目录；与当前设置不一致说明是过期结果。 */
  dir: string;
  skills: LocalSkillInfo[];
  /** 不影响使用的异常（frontmatter 缺字段、技能重名等）。 */
  warnings: string[];
}

/** 读取到的本地技能文件。 */
export interface LocalSkillContent {
  /** 正文（SKILL.md 已去掉 frontmatter）。 */
  content: string;
  /** 文件过长，只保留了开头部分。 */
  truncated: boolean;
  /** 实际加载的文件，相对技能目录。 */
  path: string;
  /** 技能目录内的附带文件（仅加载主文件时返回）。 */
  files: string[];
}

/** 技能域选项（技能列表 / 编辑弹窗的展示名；顺序即筛选器与下拉的顺序）。 */
export const SKILL_DOMAINS: { value: SkillDomain; label: string }[] = [
  { value: "ssh", label: "终端助手" },
  { value: "db", label: "数据库助手" },
  { value: "desktop", label: "桌面助手" },
];

export interface AiSettings {
  providers: ProviderConfig[];
  active: string | null;
  /** SSH 智能体配置。 */
  sshAgent: SshAgentSettings;
  /** SQL 智能体配置。 */
  sqlAgent: SqlAgentSettings;
  /** 本地文件读写配置。 */
  fileAccess: FileAccessSettings;
  /** 可复用 skill 列表（注入对应 domain 的 system prompt）。 */
  skills?: SkillConfig[];
  /** 本地技能目录（Agent Skills 格式：`<技能>/SKILL.md`）；空串 = 未配置。 */
  localSkillsDir?: string;
  /** 是否把本地技能的名称 + 描述注入智能体提示词（模型据此按需加载）。 */
  localSkillsCatalog?: boolean;
  /** 旧字段（向后兼容读取，不再写出；store 加载时迁移到 sshAgent）。 */
  commandWhitelist?: string[];
  autoApproveWhitelist?: boolean;
  terminalVisualization?: boolean;
}

/** SQL 执行模式选项（设置页用）。 */
export const SQL_MODE_OPTIONS: { value: SqlExecMode; label: string; desc: string }[] = [
  {
    value: "readonly",
    label: "只读",
    desc: "仅允许 SELECT/SHOW/EXPLAIN/DESCRIBE，最安全",
  },
  {
    value: "restricted",
    label: "受限写",
    desc: "只读 + INSERT/UPDATE/DELETE，DDL 仍需确认",
  },
  {
    value: "full",
    label: "自由",
    desc: "允许一切（危险操作仍走人工确认）",
  },
];

/** 一条快捷命令（终端底部按钮栏 + 可选快捷键绑定）。 */
export interface ShortcutCommand {
  id: string;
  /** 按钮显示文字。 */
  label: string;
  /** 要发送的命令（不含换行，执行时自动追加）。 */
  command: string;
  /** 可选快捷键，如 "Ctrl+1" / "F1"。 */
  shortcut?: string | null;
  /** 所属分组名称，为空表示未分组。 */
  group?: string | null;
}

export interface ShortcutSettings {
  commands: ShortcutCommand[];
  /** 有序分组名列表（用于标签页排序）。 */
  groups?: string[];
  /** 应用级快捷键绑定（action -> 组合键字符串）。 */
  app?: AppShortcuts;
  /** 终端快捷命令栏是否展开（多行换行显示全部命令）。持久化。 */
  expanded?: boolean;
}

/**
 * 应用级快捷键动作标识。
 *
 * 这些动作由前端全局 keydown 监听器分发，键可在"设置 → 快捷键"中自定义。
 */
export type AppShortcutAction =
  | "newTab" // 新建终端（连接默认/最近会话）
  | "closeTab" // 关闭当前终端
  | "nextTab" // 下一个终端
  | "prevTab" // 上一个终端
  | "copy" // 复制选中文本
  | "paste" // 粘贴
  | "toggleAi" // 展开/收起 AI 面板
  | "search" // 终端搜索
  | "focusSessions"; // 聚焦会话树搜索框

/** 应用级快捷键绑定：action -> 组合键（如 "Ctrl+T"），值为空表示未绑定。 */
export type AppShortcuts = Partial<Record<AppShortcutAction, string>>;

/** 应用级快捷键动作的元信息（用于设置页展示）。 */
export interface AppShortcutMeta {
  action: AppShortcutAction;
  label: string;
  description: string;
  /** 默认组合键。 */
  defaultKey: string;
}

/** 所有应用级快捷键动作的元信息（顺序即设置页展示顺序）。 */
export const APP_SHORTCUT_METAS: AppShortcutMeta[] = [
  { action: "newTab", label: "新建终端", description: "快速连接最近一次成功连接的会话", defaultKey: "Ctrl+T" },
  { action: "closeTab", label: "关闭终端", description: "关闭当前活动终端", defaultKey: "Ctrl+W" },
  { action: "nextTab", label: "下一个终端", description: "切换到右侧标签", defaultKey: "Ctrl+Tab" },
  { action: "prevTab", label: "上一个终端", description: "切换到左侧标签", defaultKey: "Ctrl+Shift+Tab" },
  { action: "copy", label: "复制", description: "复制终端选中文本", defaultKey: "Ctrl+Shift+C" },
  { action: "paste", label: "粘贴", description: "粘贴到终端", defaultKey: "Ctrl+Shift+V" },
  { action: "toggleAi", label: "切换 AI 面板", description: "展开/收起右侧 AI 助手", defaultKey: "Ctrl+I" },
  { action: "search", label: "终端搜索", description: "打开终端搜索", defaultKey: "Ctrl+F" },
  { action: "focusSessions", label: "搜索会话", description: "聚焦会话树过滤框", defaultKey: "Ctrl+P" },
];

/** 默认应用快捷键（从元信息派生）。 */
export function defaultAppShortcuts(): AppShortcuts {
  const out: AppShortcuts = {};
  for (const m of APP_SHORTCUT_METAS) out[m.action] = m.defaultKey;
  return out;
}

export interface Settings {
  terminal: TerminalSettings;
  ai: AiSettings;
  shortcuts: ShortcutSettings;
  firstRun: boolean;
  /** 会话侧栏宽度（px）。 */
  sidebarWidth: number;
  /** 会话侧栏是否收起（收起后仅剩窄条展开按钮）。默认 false（展开）。 */
  sidebarCollapsed: boolean;
  /** 最近成功连接的会话 id（最近的在前）。 */
  recentSessionIds: string[];
  /** 是否启用锁定功能（导航栏显示「锁定」按钮）。默认 true。 */
  vaultLockEnabled: boolean;
  /**
   * 点击窗口关闭按钮时最小化到托盘（不退出程序）。默认 true。
   *
   * 开启时托盘图标常驻，关闭后连接/页面状态保留，真正退出走托盘菜单
   * 「退出 X-Term」；关闭时恢复原有行为（有活动会话时确认后退出）。
   */
  closeToTray: boolean;
  /** Git 配置同步（仓库地址等非机密项；访问令牌与同步口令由保险库加密另存）。 */
  configSync: ConfigSyncSettings;
  /** 日志审计（记录哪些类型的操作、保留多久）。 */
  audit: AuditSettings;
}

/** 日志审计设置，与后端 config.rs::AuditSettings 对应。 */
export interface AuditSettings {
  /** 审计总开关。关闭后所有分类都不再记录（已有记录保留）。 */
  enabled: boolean;
  /** 记录 AI 助手的工具调用（exec_ssh / exec_sql / 文件读写 / 桌面操作）。 */
  aiTool: boolean;
  /** 记录外部客户端经 MCP 服务端发起的调用。 */
  mcp: boolean;
  /** 记录在终端里执行的命令。 */
  terminal: boolean;
  /** 记录 SQL 控制台里执行的语句。 */
  sql: boolean;
  /** 记录安全相关事件（保险库、凭据、连接、传输、备份、设置变更）。 */
  security: boolean;
  /** 记录保留天数，超过的记录在应用启动后首次写审计时清理；0 = 永不清理。 */
  retentionDays: number;
}

/** 审计设置的默认值（与后端 AuditSettings::default 一致）。 */
export function defaultAuditSettings(): AuditSettings {
  return {
    enabled: true,
    aiTool: true,
    mcp: true,
    terminal: true,
    sql: true,
    security: true,
    retentionDays: 180,
  };
}

/** Git 配置同步设置，与后端 config.rs::ConfigSyncSettings 对应。 */
export interface ConfigSyncSettings {
  /** Git 仓库地址（https:// 、ssh:// 、git@ 或本地绝对路径）。空 = 未配置。 */
  repoUrl: string;
  /** 分支名，空 = main。 */
  branch: string;
  /** HTTPS 鉴权：token（访问令牌）/ none（公开仓库或由系统 git 提供凭据）。SSH 地址忽略。 */
  authType: "token" | "none";
  /** 提交作者名，空 = X-Term。 */
  gitName: string;
  /** 提交作者邮箱，空 = x-term@localhost。 */
  gitEmail: string;
  /** 本机名称（出现在提交信息里）。空 = 主机名。 */
  deviceName: string;
  /** 自动同步间隔（分钟），0 = 关闭。 */
  autoSyncMinutes: number;
}

export type ChatRole = "system" | "user" | "assistant" | "tool";

/** 一张多模态图片（用户消息附带）。与后端 provider.rs 的 ImagePart 对应。 */
export interface ImagePart {
  /** MIME 类型，如 image/png / image/jpeg。 */
  mimeType: string;
  /** 图片原始字节的 base64 编码（不含 data: URL 前缀）。 */
  dataBase64: string;
}

export interface ChatMessage {
  role: ChatRole;
  content: string;
  /** assistant 角色且本轮有工具调用时存在。 */
  toolCalls?: ToolCall[];
  /** tool 角色时存在（对应工具调用 id）。 */
  toolCallId?: string;
  /** 用户消息附带的多模态图片（后端按厂商协议转成图片块）。 */
  images?: ImagePart[];
}

// ---------------------------------------------------------------------------
// AI 工具调用
// ---------------------------------------------------------------------------

export interface ToolCall {
  id: string;
  name: string;
  /** 已解析的参数对象。 */
  arguments: Record<string, unknown>;
}

export interface ToolResult {
  ok: boolean;
  output: string;
}

/** exec_sql 终端可视化回显事件（对应后端 ai:sql_result）。
 *  SQL 控制台（命令行模式）据此把 AI 执行的 SQL 与结构化结果回显进输出流。 */
export interface AiSqlResultEvent {
  /** 触发执行的 AI 请求 id（调试用，控制台不依赖它路由）。 */
  requestId: string;
  /** 执行该 SQL 的数据库连接 id（控制台据此把结果回显到对应连接的标签）。 */
  dbConnId: string;
  /** 执行的 SQL 文本。 */
  sql: string;
  /** 结果列名（非查询语句为空）。 */
  columns: string[];
  /** 结果行（每行按列顺序的字符串值）。 */
  rows: string[][];
  /** 非查询语句的影响行数（SELECT 为行数）。 */
  affected: number;
  /** 执行耗时（毫秒）。 */
  elapsedMs: number;
  /** 执行错误信息（成功为 null）。 */
  error: string | null;
}

// ---------------------------------------------------------------------------
// DB profile（MySQL / PostgreSQL）
// ---------------------------------------------------------------------------

/** 数据库类型（与后端 normalize_kind 归一化后的值一致）。 */
export type DbKind = "mysql" | "postgres" | "sqlite";

export interface DbProfile {
  id: string;
  name: string;
  kind: DbKind | string;
  host: string;
  port: number;
  username: string;
  defaultDatabase: string | null;
  credentialId: string | null;
  sshSessionConfigId: string | null;
  groupId: string | null;
  createdAt: string;
}

/** 数据库连接分组。 */
export interface DbGroup {
  id: string;
  name: string;
  parentId: string | null;
  sortOrder: number;
  createdAt: string;
}

export interface QueryResult {
  columns: string[];
  rows: string[][];
  affected: number;
  /** 结果是否被 limit 截断（查询实际返回超过 limit 行）。 */
  truncated?: boolean;
}

/** SQL 控制台查询结果事件。对应后端 db:query_result。 */
export interface DbQueryResultEvent {
  queryId: string;
  columns: string[];
  rows: string[][];
  affected: number;
  /** 结果是否被 limit 截断。 */
  truncated?: boolean;
  error: string | null;
  elapsedMs: number;
}

/** SQL 文件导出 / 执行（source）的进度事件。对应后端 db:file_progress。 */
export interface DbFileProgressEvent {
  connId: string;
  /** 操作类型：export（导出）| source（执行 SQL 文件）。 */
  op: "export" | "source";
  /** 已完成量：导出为已写出的行数，source 为已执行的语句数。 */
  done: number;
  /** 总量：导出未知为 0；source 为语句总数。 */
  total: number;
  /** source：累计影响行数（导出为 0）。 */
  affected: number;
}

// ---------------------------------------------------------------------------
// 应用自更新
// ---------------------------------------------------------------------------

/** 更新清单（自建服务器上的 update.json）。对应后端 UpdateManifest。 */
export interface UpdateManifest {
  /** 远端最新版本号。 */
  version: string;
  /** 更新日志 / 发布说明。 */
  notes: string;
  /** 安装包下载地址（必须是 https）。 */
  url: string;
  /** 安装包 sha256（64 位十六进制，必填）。 */
  sha256: string;
  /** 清单签名（Ed25519，base64）：覆盖 version 与 sha256，由后端用内置公钥校验。 */
  signature: string;
}

/** 更新下载进度事件。对应后端 update:progress。 */
export interface UpdateProgressEvent {
  received: number;
  total: number;
  percent: number;
}

/** 关于页应用信息。对应后端 UpdateInfo。 */
export interface UpdateInfo {
  currentVersion: string;
  manifestUrl: string;
  dataDir: string;
  tauriVersion: string;
}

