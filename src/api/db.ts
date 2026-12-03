import { invoke } from "@tauri-apps/api/core";
import type { DbGroup, DbProfile, QueryResult } from "./types";

export function dbListProfiles(): Promise<DbProfile[]> {
  return invoke<DbProfile[]>("db_list_profiles");
}

export function dbSaveProfile(profile: DbProfile): Promise<void> {
  return invoke<void>("db_save_profile", { profile });
}

export function dbDeleteProfile(id: string): Promise<void> {
  return invoke<void>("db_delete_profile", { id });
}

// --- DB 分组 ---
export function dbListGroups(): Promise<DbGroup[]> {
  return invoke<DbGroup[]>("db_list_groups");
}

export function dbSaveGroup(group: DbGroup): Promise<void> {
  return invoke<void>("db_save_group", { group });
}

export function dbDeleteGroup(id: string): Promise<void> {
  return invoke<void>("db_delete_group", { id });
}

/** 连接一个 DB profile，返回 connId。 */
export function dbConnect(profileId: string): Promise<string> {
  return invoke<string>("db_connect", { profileId });
}

export function dbDisconnect(connId: string): Promise<void> {
  return invoke<void>("db_disconnect", { connId });
}

/** 切换连接的当前库（schema）。之后该连接上的查询自动带 USE，SQL 无需库前缀。 */
export function dbUseDatabase(connId: string, database: string | null): Promise<void> {
  return invoke<void>("db_use_database", { connId, database });
}

/**
 * 执行 SQL，结果通过 db:query_result 事件推送（含 queryId）。
 * 注意：本 invoke 会等到后端 SQL 执行完才 resolve；事件先于 invoke resolve 到达。
 * @param readOnly 只读模式：后端强制校验（前端判定可被绕过，必须由后端兜底）。
 */
export function dbExecSql(
  connId: string,
  sql: string,
  queryId: string,
  readOnly = false
): Promise<void> {
  return invoke<void>("db_exec_sql", { connId, sql, queryId, readOnly });
}

/** 列出表。database 省略时列当前库；指定时列该库（SHOW TABLES FROM <db>）。 */
export function dbListTables(connId: string, database?: string): Promise<string[]> {
  return invoke<string[]>("db_list_tables", { connId, database: database ?? null });
}

/** 列出服务器上所有可访问的数据库（SHOW DATABASES）。 */
export function dbListDatabases(connId: string): Promise<string[]> {
  return invoke<string[]>("db_list_databases", { connId });
}

export function dbDescribeTable(connId: string, table: string): Promise<QueryResult> {
  return invoke<QueryResult>("db_describe_table", { connId, table });
}

/** 获取 SHOW CREATE TABLE 的 DDL 文本（用于 AI 拖表附加表结构上下文）。 */
export function dbShowCreateTable(
  connId: string,
  database: string | null,
  table: string
): Promise<string> {
  return invoke<string>("db_show_create_table", { connId, database, table });
}

// ---------------------------------------------------------------------------
// 多厂商扩展（能力开关 / 浏览模式 / 脚本执行）
// ---------------------------------------------------------------------------

/** 连接的方言能力（UI 显隐的单一事实来源，前端不写 if kind ===）。 */
export interface DbCapabilities {
  supportsComment: boolean;
  supportsAutoIncrement: boolean;
  supportsCreateDatabase: boolean;
  multipleDatabases: boolean;
  /** 类型建议列表（建表/改列 UI 用）。 */
  columnTypes: string[];
}

/** 连接的方言能力。 */
export function dbCapabilities(connId: string): Promise<DbCapabilities> {
  return invoke<DbCapabilities>("db_capabilities", { connId });
}

/**
 * 生成分页浏览 SELECT（只生成文本不执行）：方言分页差异（LIMIT/OFFSET vs
 * FETCH）收敛在后端。点表浏览/翻页时调用。
 */
export function dbDefaultTableQuery(
  connId: string,
  table: string,
  limit: number,
  offset: number
): Promise<string> {
  return invoke<string>("db_default_table_query", { connId, table, limit, offset });
}

/** SQL 控制台的执行前判定结果（`db_classify_sql` 返回）。 */
export interface SqlGuard {
  /** 实际将被执行的语句（输入里最后一条非空语句）。 */
  statement: string;
  /** 多语句里最后一个 USE 的库名；null = 本次不需要切库。 */
  useDatabase: string | null;
  /** 只读模式的拒绝原因；null = 放行。 */
  readonlyBlocked: string | null;
  /** 危险二次确认的原因；null = 无需确认。 */
  danger: string | null;
}

/**
 * 执行前判定（引号/注释感知的切分 + 只读闸门 + 危险判定，全部在后端）。
 *
 * 前端不再自己猜关键字：行尾注释（`DELETE FROM t -- x`）、块注释
 * （`DROP/**\/TABLE`）、字符串里的分号（`SELECT ';'`）都不会绕过判定。
 */
export function dbClassifySql(connId: string, sql: string): Promise<SqlGuard> {
  return invoke<SqlGuard>("db_classify_sql", { connId, sql });
}

/** 脚本中一条语句的执行结果。 */
export interface ScriptStmtResult {
  /** 语句起始行号（1-based，失败定位）。 */
  line: number;
  /** 语句前 200 字符预览。 */
  sqlPreview: string;
  affected: number;
  /** 出错信息；null = 成功。 */
  error: string | null;
}

/** 按方言切分 SQL 脚本并逐条执行（首错即停）。 */
export function dbExecuteScript(
  connId: string,
  script: string,
  readOnly: boolean
): Promise<ScriptStmtResult[]> {
  return invoke<ScriptStmtResult[]>("db_execute_script", { connId, script, readOnly });
}

// ---------------------------------------------------------------------------
// SQL 文件导出 / 执行（source）
//
// 后端引擎与 DB MCP 的 export_sql / source_sql 共用（database::sqlfile）。
// ---------------------------------------------------------------------------

/** 导出请求。`table` 与 `sql` 二选一。 */
export interface DbExportSqlReq {
  /** 单表模式：表名（可带限定名）。与 tables / sql 三选一。 */
  table?: string | null;
  /** 多表 / 整库模式：多张表名数组（可带限定名）。与 table / sql 三选一。 */
  tables?: string[] | null;
  /** 查询模式：一条只读查询。与 table / tables 三选一。 */
  sql?: string | null;
  /** 查询模式必填：INSERT 的目标表名。 */
  insertInto?: string | null;
  /** 单表模式可选：行过滤条件（带不带 WHERE 关键字都可以）。 */
  filter?: string | null;
  /** 表模式：附带建表语句（是否先写 DROP 由 dropTable 控制）。 */
  withDdl: boolean;
  /** 表模式且 withDdl=true 时：是否在建表前写入 DROP TABLE/VIEW IF EXISTS（默认 true）。 */
  dropTable?: boolean;
  /** 导出数据行（INSERT）；false = 仅结构。 */
  withData: boolean;
}

/** 导出结果。 */
export interface DbExportSqlSummary {
  /** 导出对象描述（如「表 `app`.`orders`」）。 */
  object: string;
  rows: number;
  bytes: number;
  elapsedMs: number;
}

/**
 * 把表 / 查询结果导出为本地 SQL 文件。只读操作（查询 + 写本地文件），只读模式下
 * 同样可用。同名文件会被覆盖；中途失败会删除不完整的文件。进度经
 * `db:file_progress`（op = "export"）事件推送。
 */
export function dbExportSqlFile(
  connId: string,
  req: DbExportSqlReq,
  path: string
): Promise<DbExportSqlSummary> {
  return invoke<DbExportSqlSummary>("db_export_sql_file", { connId, req, path });
}

/** 预检时的一条危险语句（DROP / TRUNCATE / 无 WHERE 的 DELETE 等）。 */
export interface DbSqlFileDanger {
  line: number;
  preview: string;
  reason: string;
}

/** SQL 文件预检结果（只做静态判定，不执行）。 */
export interface DbSqlFileCheck {
  statementCount: number;
  sizeBytes: number;
  /** 只读模式下第一条不被允许的语句（含行号与原因）；null = 全部放行。 */
  readOnlyBlocked: string | null;
  dangerCount: number;
  /** 危险语句（最多前 50 条，总量见 dangerCount）。 */
  dangers: DbSqlFileDanger[];
}

/** 预检本地 SQL 文件：语句数 / 危险语句 / 只读模式是否放行。 */
export function dbCheckSqlFile(connId: string, path: string): Promise<DbSqlFileCheck> {
  return invoke<DbSqlFileCheck>("db_check_sql_file", { connId, path });
}

/** 一条语句执行失败的信息。 */
export interface DbSqlFileFailure {
  /** 语句序号（从 0 起）。 */
  index: number;
  /** 语句在文件中的行号（1-based）。 */
  line: number;
  preview: string;
  message: string;
}

/** source 的结果。不会回滚：失败或停止之前执行成功的语句已经生效。 */
export interface DbSourceSqlSummary {
  statementCount: number;
  executed: number;
  affected: number;
  elapsedMs: number;
  cancelled: boolean;
  failure: DbSqlFileFailure | null;
}

/**
 * 执行（source）本地 SQL 文件：在同一条独占连接上顺序执行、首错即停。
 * `readOnly`：只读模式下先整份复核，任何一条语句不被允许就整体拒绝。
 * 进度经 `db:file_progress`（op = "source"）事件推送。
 */
export function dbSourceSqlFile(
  connId: string,
  path: string,
  readOnly: boolean
): Promise<DbSourceSqlSummary> {
  return invoke<DbSourceSqlSummary>("db_source_sql_file", { connId, path, readOnly });
}

/** 停止该连接上正在进行的导出 / 执行 SQL 文件。返回是否有正在进行的操作。 */
export function dbCancelSqlFile(connId: string): Promise<boolean> {
  return invoke<boolean>("db_cancel_sql_file", { connId });
}

/** 拖拽数据传输用的表节点载荷类型。 */
export interface DraggedTable {
  /** 来源连接 id，用于校验是否与 AI 面板当前连接一致。 */
  connId: string;
  /** 库名（可空，表示当前默认库）。 */
  database: string | null;
  /** 表名。 */
  table: string;
}

// AI 工具调用相关命令。

export function aiExecuteTool(toolCallId: string): Promise<void> {
  return invoke<void>("ai_execute_tool", { toolCallId });
}

export function aiCancelTool(toolCallId: string): Promise<void> {
  return invoke<void>("ai_cancel_tool", { toolCallId });
}

/** ask_user_question 的单个回答（提交问题表单时逐题回传）。 */
export interface AskUserAnswer {
  id: string;
  /** 勾选的选项 label（无选项/未勾选为空数组）。 */
  selected?: string[];
  /** 自由输入文本（单选时覆盖 selected）。 */
  custom?: string | null;
}

/**
 * 回传 ask_user_question 的用户回答（前端问题表单「提交/取消」触发）。
 * `answered=false`（取消）时 answers 应为空数组。
 */
export function aiAskUserRespond(
  toolCallId: string,
  answered: boolean,
  answers: AskUserAnswer[],
): Promise<void> {
  return invoke<void>("ai_ask_user_respond", { toolCallId, answered, answers });
}

/**
 * 把一条命令加入 SSH 命令白名单并持久化到 settings.json。
 * 卡片"加入白名单并执行"按钮触发；后端把命令**收窄为前缀**后写入
 * （`systemctl restart nginx` → `systemctl restart nginx`，而不是 `systemctl`），
 * 返回实际写入的条目。含元字符 / 敏感路径 / 危险命令会被拒绝并抛出原因。
 */
export function aiAddToWhitelist(command: string): Promise<string> {
  return invoke<string>("ai_add_to_whitelist", { command });
}

/** 内置默认 SSH 命令白名单（唯一来源在后端；设置页「恢复默认」用）。 */
export function aiDefaultCommandWhitelist(): Promise<string[]> {
  return invoke<string[]>("ai_default_command_whitelist");
}
