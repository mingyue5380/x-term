import { invoke } from "@tauri-apps/api/core";

// 日志审计：操作记录（SQLite 的 audit_events 表）与会话日志（终端输出日志文件）。
// 写入在后端各执行路径上完成（见 src-tauri/src/audit.rs），这里只有查询 / 导出 / 清空。

/** 审计分类（即 audit_events.category，与设置里的开关一一对应）。 */
export type AuditCategory = "ai_tool" | "mcp" | "terminal" | "sql" | "security";

/** 分类选项：value 用于筛选，label 用于展示。顺序即筛选下拉的顺序。 */
export const AUDIT_CATEGORIES: { value: AuditCategory; label: string }[] = [
  { value: "ai_tool", label: "AI 工具调用" },
  { value: "mcp", label: "MCP 调用" },
  { value: "terminal", label: "终端命令" },
  { value: "sql", label: "SQL 执行" },
  { value: "security", label: "安全事件" },
];

/** 一条审计事件。字段含义见后端 storage/audit_repo.rs::AuditEvent。 */
export interface AuditEvent {
  id: number;
  /** 发生时间（UTC ISO-8601）。 */
  ts: string;
  category: AuditCategory | string;
  /** 发起方：`ai:ssh` / `mcp:db` / `terminal` / `sql-console` / `vault` / `system` 等。 */
  source: string;
  /** 动作：工具名、`exec`、`vault_unlock` 等。 */
  action: string;
  /** 操作对象：会话名、连接名、保险库等。 */
  target: string;
  /** 一行摘要。 */
  summary: string;
  /** 详情（JSON 字符串）。 */
  detail: string | null;
  /** `ok` | `error` | `rejected` | `cancelled`。 */
  result: string;
  /** `manual` | `auto` | `rejected` | `timeout` | `cancelled` | `blocked`；不需要审批的为 null。 */
  approval: string | null;
  durationMs: number | null;
}

/** 查询条件。空字段不过滤；`beforeId` 是向下翻页的游标。 */
export interface AuditFilter {
  categories?: AuditCategory[];
  result?: string;
  approval?: string;
  target?: string;
  /** 关键字：匹配摘要或详情。 */
  keyword?: string;
  /** 起止时间（ISO-8601，UTC；与后端的 ts 同格式，可按字符串比较）。 */
  since?: string;
  until?: string;
  beforeId?: number;
  limit?: number;
}

export interface AuditPage {
  items: AuditEvent[];
  /** 满足条件的总条数。 */
  total: number;
  /** 是否还有更早的记录。 */
  hasMore: boolean;
}

export function auditList(filter: AuditFilter): Promise<AuditPage> {
  return invoke<AuditPage>("audit_list", { filter });
}

/** 最近出现过的操作对象（筛选下拉用）。 */
export function auditTargets(): Promise<string[]> {
  return invoke<string[]>("audit_targets");
}

/** 清空审计记录；`before` 有值时只清空早于该时间的。返回删除条数。 */
export function auditClear(before?: string | null): Promise<number> {
  return invoke<number>("audit_clear", { before: before ?? null });
}

/** 把满足条件的记录全部导出到文件（CSV 带 BOM，Excel 可直接打开）。返回导出条数。 */
export function auditExport(
  path: string,
  fmt: "json" | "csv",
  filter: AuditFilter,
): Promise<number> {
  return invoke<number>("audit_export", { path, fmt, filter });
}

// ---------------------------------------------------------------------------
// 会话日志（终端输出日志文件）
// ---------------------------------------------------------------------------

/** 一个日志文件（数据目录 logs/ 下）。 */
export interface LogFile {
  /** 文件名（也是读取时的标识）。 */
  name: string;
  size: number;
  /** 最后写入时间（Unix 毫秒）。 */
  modified: number | null;
  /** 会话名（从文件名解析）。 */
  session: string;
  /** 会话开始时间（本地时间 `yyyy-MM-dd HH:mm:ss`）。 */
  startedAt: string | null;
}

export function auditLogFiles(): Promise<LogFile[]> {
  return invoke<LogFile[]>("audit_log_files");
}

/**
 * 日志文件的一段内容。两端都对齐到 UTF-8 字符边界，`offset / endOffset` 按字节计——
 * `data` 是有损解码后的文本，字符数不等于字节数，拼接必须用这两个值。
 */
export interface LogChunk {
  name: string;
  /** 文件总大小。 */
  size: number;
  offset: number;
  endOffset: number;
  data: string;
  /**
   * 这一段是否从一行的开头起。为 false 表示开头是半行：要么是跟随最新时接着上一段
   * 末尾没写完的那行读的，要么这一行比读取窗口还长。
   */
  startsAtLine: boolean;
  hasMoreBefore: boolean;
  hasMoreAfter: boolean;
}

/**
 * 读日志文件的一段。
 * - `backward` 为 false：从 `offset` 往后读（不对齐行首，用于接续）；`offset` 为空时
 *   读文件末尾并从整行开始。
 * - `backward` 为 true：读 `offset` 之前的一段，从整行开始（用于加载更早的内容）。
 */
export function auditLogRead(
  name: string,
  offset: number | null,
  length: number,
  backward = false,
): Promise<LogChunk> {
  return invoke<LogChunk>("audit_log_read", { name, offset, length, backward });
}

// ---------------------------------------------------------------------------
// 展示用：时间 / 标签
// ---------------------------------------------------------------------------

const pad = (n: number, w: number) => String(n).padStart(w, "0");

/** 审计时间：今天只显示时分秒，否则带日期（本地时间）。无法解析时原样返回。 */
export function formatAuditTime(ts: string): string {
  const d = new Date(ts);
  if (Number.isNaN(d.getTime())) return ts;
  const now = new Date();
  const sameDay =
    d.getFullYear() === now.getFullYear() &&
    d.getMonth() === now.getMonth() &&
    d.getDate() === now.getDate();
  const hms = `${pad(d.getHours(), 2)}:${pad(d.getMinutes(), 2)}:${pad(d.getSeconds(), 2)}`;
  return sameDay ? hms : `${pad(d.getMonth() + 1, 2)}-${pad(d.getDate(), 2)} ${hms}`;
}

/** 完整的本地时间（详情里用）。 */
export function formatAuditTimeFull(ts: string): string {
  const d = new Date(ts);
  if (Number.isNaN(d.getTime())) return ts;
  return `${d.getFullYear()}-${pad(d.getMonth() + 1, 2)}-${pad(d.getDate(), 2)} ${pad(
    d.getHours(),
    2,
  )}:${pad(d.getMinutes(), 2)}:${pad(d.getSeconds(), 2)}`;
}

/** Unix 毫秒 → 本地 `yyyy-MM-dd HH:mm`。 */
export function formatUnixMs(ms: number | null): string {
  if (ms === null) return "-";
  const d = new Date(ms);
  return `${d.getFullYear()}-${pad(d.getMonth() + 1, 2)}-${pad(d.getDate(), 2)} ${pad(
    d.getHours(),
    2,
  )}:${pad(d.getMinutes(), 2)}`;
}

/** 分类的展示名（未知分类原样显示）。 */
export function categoryLabel(category: string): string {
  return AUDIT_CATEGORIES.find((c) => c.value === category)?.label ?? category;
}

/** 分类标签的颜色。 */
export type TagType = "primary" | "success" | "warning" | "info" | "danger";

export function categoryTagType(category: string): TagType {
  switch (category) {
    case "ai_tool":
      return "warning";
    case "mcp":
      return "primary";
    case "terminal":
      return "info";
    case "sql":
      return "success";
    case "security":
      return "danger";
    default:
      return "info";
  }
}

export function resultLabel(result: string): string {
  switch (result) {
    case "ok":
      return "成功";
    case "error":
      return "失败";
    case "rejected":
      return "被拒绝";
    case "cancelled":
      return "已取消";
    default:
      return result;
  }
}

export function resultTagType(result: string): TagType {
  switch (result) {
    case "ok":
      return "success";
    case "error":
      return "danger";
    case "rejected":
      return "warning";
    default:
      return "info";
  }
}

export function approvalLabel(approval: string | null): string {
  switch (approval) {
    case null:
      return "";
    case "manual":
      return "人工确认";
    case "auto":
      return "自动放行";
    case "rejected":
      return "用户拒绝";
    case "timeout":
      return "确认超时";
    case "cancelled":
      return "已取消";
    case "blocked":
      return "策略拦截";
    default:
      return approval;
  }
}

/** 发起方的展示名：`ai:ssh` → `AI·终端`，未登记的原样显示。 */
export function sourceLabel(source: string): string {
  const [family, key] = source.split(":");
  const keyLabel: Record<string, string> = {
    ssh: "终端",
    db: "数据库",
    desktop: "桌面",
    file: "文件",
  };
  if (family === "ai" || family === "mcp") {
    return `${family.toUpperCase()}·${keyLabel[key ?? ""] ?? key ?? ""}`;
  }
  const labels: Record<string, string> = {
    terminal: "终端",
    "sql-console": "SQL 控制台",
    system: "系统",
    vault: "保险库",
    sftp: "SFTP",
    backup: "备份",
    "config-sync": "配置同步",
    mcp: "MCP 服务端",
    settings: "设置",
  };
  return labels[source] ?? source;
}

/** 耗时：< 1 秒显示毫秒，否则显示秒（保留一位小数）。 */
export function formatDuration(ms: number | null): string {
  if (ms === null) return "";
  return ms < 1000 ? `${ms} ms` : `${(ms / 1000).toFixed(1)} s`;
}
