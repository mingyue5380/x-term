import { defineStore } from "pinia";
import { ref } from "vue";
import * as mcpApi from "@/api/mcp";
import type { McpKind, McpInstanceConfig, McpServerStatus, McpApprovalRequest } from "@/api/mcp";

/**
 * MCP（Model Context Protocol）服务端状态。
 *
 * 三个独立 MCP 实例：
 * - SSH MCP（ssh）：对外暴露 exec_ssh + 文件工具，绑定一个 SSH 会话。
 * - DB MCP（db）：对外暴露 exec_sql，绑定一个 DB profile；多会话模式下勾选多个
 *   连接，由外部 AI 按工具参数 target 自选数据库。
 * - File MCP（file）：对外暴露 list_files/upload_file/download_file，绑定一个文件账号
 *   （S3 / FTP / FTPS / SMB / NFS）。
 * 各自独立配置（host/port/token/resourceId）与运行状态。
 *
 * 待确认请求队列（pendingApprovals）由全局浮层 McpApprovalToast 呈现——外部客户端
 * 发起的工具调用与当前页面无关，属全局事件。
 */
export const useMcpStore = defineStore("mcp", () => {
  /** 三个 kind 各自的配置（从 mcp.json 加载）。 */
  const sshConfig = ref<McpInstanceConfig>(makeDefault("ssh"));
  const dbConfig = ref<McpInstanceConfig>(makeDefault("db"));
  const fileConfig = ref<McpInstanceConfig>(makeDefault("file"));

  /** 三个 kind 各自的运行状态。 */
  const sshStatus = ref<McpServerStatus>({ running: false, host: "", port: 0, endpoint: "" });
  const dbStatus = ref<McpServerStatus>({ running: false, host: "", port: 0, endpoint: "" });
  const fileStatus = ref<McpServerStatus>({ running: false, host: "", port: 0, endpoint: "" });

  /** 各 kind 操作的按钮 loading。 */
  const loading = ref<Record<McpKind, boolean>>({ ssh: false, db: false, file: false });

  /** 待确认的请求队列（按到达顺序）。 */
  const pendingApprovals = ref<McpApprovalRequest[]>([]);

  /** 正在回结果（允许/拒绝）的请求 id，防止连点重复提交。 */
  const respondingIds = ref<Set<string>>(new Set());

  /** 该 kind 的默认配置。 */
  function makeDefault(kind: McpKind): McpInstanceConfig {
    const port = kind === "ssh" ? 8765 : kind === "db" ? 8766 : 8767;
    return {
      enabled: false,
      host: "127.0.0.1",
      port,
      token: undefined,
      resourceId: undefined,
      resourceIds: undefined,
      resourceMode: "bound",
      boundSource: "config",
      boundDatabase: undefined,
      runMode: "manual",
      enableLog: true,
      // 堡垒机模式：目标会话空闲 15 分钟自动回收（0 = 不回收）。
      idleTimeoutMinutes: 15,
      // 堡垒机模式：登录后命令（如 sudo su -）；默认不执行。
      postLoginCommand: undefined,
      // 「连接保持」：已认证的连接空闲保持 30 分钟（0 = 不保持）。
      // 会话配置 / 多机模式（exec 连接缓存）与堡垒机模式（基础连接）共用。
      baseIdleMinutes: 30,
      // 对外开放本地技能库（技能目录在「设置 › AI › 技能」配置）。
      exposeSkills: true,
    };
  }

  /** 取该 kind 的配置/状态引用。 */
  function configOf(kind: McpKind) {
    if (kind === "ssh") return sshConfig;
    if (kind === "db") return dbConfig;
    return fileConfig;
  }
  function statusOf(kind: McpKind) {
    if (kind === "ssh") return sshStatus;
    if (kind === "db") return dbStatus;
    return fileStatus;
  }

  /** 加载三个 kind 的配置与状态。 */
  async function loadAll() {
    await Promise.all([
      loadConfig("ssh"),
      loadConfig("db"),
      loadConfig("file"),
      refresh("ssh"),
      refresh("db"),
      refresh("file"),
    ]);
  }

  /** 加载该 kind 的配置。 */
  async function loadConfig(kind: McpKind) {
    try {
      configOf(kind).value = await mcpApi.mcpLoadConfig(kind);
    } catch {
      /* 读失败保持默认 */
    }
  }

  /** 保存该 kind 的配置（不重启服务）。 */
  async function saveConfig(kind: McpKind, cfg?: McpInstanceConfig) {
    const c = cfg ?? configOf(kind).value;
    await mcpApi.mcpSaveConfig(kind, c);
    configOf(kind).value = { ...c };
  }

  /**
   * 运行中热切换绑定的资源（会话配置 / 终端标签页），立即生效并持久化。
   * 服务未运行时仅保存配置（启动时生效）。
   */
  async function rebind(kind: McpKind, boundSource: "config" | "terminal", resourceId: string) {
    await mcpApi.mcpRebind(kind, boundSource, resourceId);
    const c = configOf(kind).value;
    c.boundSource = boundSource;
    c.resourceId = resourceId;
  }

  /**
   * 运行中热切换多机 / 多会话模式的授权目标集合（ssh / db + multi）。
   * resourceIds：SSH 为会话 id，DB 为数据库连接 id。
   * readOnlyResourceIds：可选，DB 多会话里标记为只读的连接 id 集合。
   * 返回 true = 已即时生效；false = 仅保存（服务未运行或以其它模式运行）。
   */
  async function rebindMulti(
    kind: McpKind,
    resourceIds: string[],
    readOnlyResourceIds?: string[],
  ): Promise<boolean> {
    const applied = await mcpApi.mcpRebindMulti(kind, resourceIds, readOnlyResourceIds);
    const c = configOf(kind).value;
    c.resourceIds = [...resourceIds];
    if (readOnlyResourceIds !== undefined) {
      c.readOnlyResourceIds = readOnlyResourceIds.length ? [...readOnlyResourceIds] : undefined;
    }
    c.resourceMode = "multi";
    return applied;
  }

  /** 拉取该 kind 的服务端状态。 */
  async function refresh(kind: McpKind) {
    try {
      statusOf(kind).value = await mcpApi.mcpStatus(kind);
    } catch {
      /* ignore */
    }
  }

  /** 启动该 kind 的服务端（用配置中的 host/port/token/resourceId）。成功后刷新状态。 */
  async function start(kind: McpKind) {
    loading.value[kind] = true;
    try {
      statusOf(kind).value = await mcpApi.mcpStart(kind);
      return statusOf(kind).value;
    } finally {
      loading.value[kind] = false;
    }
  }

  /** 停止该 kind 的服务端。 */
  async function stop(kind: McpKind) {
    loading.value[kind] = true;
    try {
      await mcpApi.mcpStop(kind);
      statusOf(kind).value = { running: false, host: "", port: 0, endpoint: "" };
    } finally {
      loading.value[kind] = false;
    }
  }

  /** 重新生成该 kind 的 token 并写回配置。 */
  async function regenerateToken(kind: McpKind) {
    const t = await mcpApi.mcpGenerateToken(kind);
    configOf(kind).value.token = t;
    return t;
  }

  /** 收到一个确认请求（由 MainLayout 的事件监听转发进来）。 */
  function onApprovalRequest(req: McpApprovalRequest) {
    pendingApprovals.value.push(req);
  }

  /** 确认请求过期（后端超时自动拒绝后 emit），移除对应浮层卡片。 */
  function onApprovalExpired(requestId: string) {
    pendingApprovals.value = pendingApprovals.value.filter((r) => r.requestId !== requestId);
  }

  /** 用户点"允许/拒绝"。向后端回结果并从队列移除。
   *  即使后端返回错误（如请求已超时清理），仍从前端队列移除，避免卡片残留。
   *  in-flight 守卫：同一请求的重复点击（连点/双击）直接忽略。 */
  async function respond(requestId: string, approved: boolean) {
    if (respondingIds.value.has(requestId)) return;
    respondingIds.value.add(requestId);
    try {
      await mcpApi.mcpRespondApproval(requestId, approved);
    } finally {
      // 无论后端是否报错都移除卡片（invoke reject 时 try 内不会执行到移除）。
      pendingApprovals.value = pendingApprovals.value.filter((r) => r.requestId !== requestId);
      respondingIds.value.delete(requestId);
    }
  }

  return {
    sshConfig,
    dbConfig,
    fileConfig,
    sshStatus,
    dbStatus,
    fileStatus,
    loading,
    pendingApprovals,
    respondingIds,
    loadAll,
    loadConfig,
    saveConfig,
    rebind,
    rebindMulti,
    refresh,
    start,
    stop,
    regenerateToken,
    onApprovalRequest,
    onApprovalExpired,
    respond,
  };
});
