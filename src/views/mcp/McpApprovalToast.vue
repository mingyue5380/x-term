<!--
  McpApprovalToast.vue — MCP 工具调用确认浮层

  外部 MCP 客户端（Claude Desktop / Cursor 等）调用 exec_ssh / exec_sql 时，
  后端不会自动执行，而是 emit `mcp:approval_request` 事件（见 mcp/approval.rs）。
  本组件订阅 store 中的 pendingApprovals 队列，以右下角浮层卡片形式逐条展示，
  用户点"允许/拒绝"后调用 store.respond → mcp_respond_approval，后端据此放行/拒绝。

  与 AI 助手的工具确认（AiPanel 内嵌卡片）不同：MCP 请求与当前页面无关，
  属全局事件，故用独立浮层而非对话内卡片。
-->
<script setup lang="ts">
import { ref } from "vue";
import { useMcpStore } from "@/stores/mcp";
import { aiAddToWhitelist } from "@/api/db";
import { ElMessage } from "element-plus";

const mcp = useMcpStore();

/** "加白名单并放行"按钮的本地处理中集合（不能用 store 的 respondingIds：
 *  respond 的防重入守卫会把它当作已在处理而直接 return，放行永远发不出去）。 */
const whitelistingIds = ref<Set<string>>(new Set());

/** 该工具是否为危险操作（前端粗判，仅用于卡片高亮；后端不做拦截）。
 *  和 ai/tools.rs 的 is_dangerous 规则保持一致：危险命令/危险 SQL 红色高亮。 */
function isDangerous(toolName: string, args: Record<string, unknown>): boolean {
  if (toolName === "exec_ssh") {
    const cmd = String(args.command ?? "");
    return /(rm\s+-[a-z]*r[a-z]*f[a-z]*\s+\/|mkfs|dd\s+if=.*of=\/dev\/|shutdown|reboot|halt|poweroff|:\(\)\s*\{|chmod\s+-R\s+777\s+\/)/i.test(
      cmd
    );
  }
  if (toolName === "exec_sql") {
    const sql = String(args.sql ?? "");
    return /^\s*(DROP|TRUNCATE)\b/i.test(sql);
  }
  return false;
}

/** 解析参数为可读的键值对展示。 */
function argEntries(args: Record<string, unknown>): Array<[string, string]> {
  return Object.entries(args).map(([k, v]) => [
    k,
    typeof v === "string" ? v : JSON.stringify(v),
  ]);
}

/** 卡片整体是否按高危样式高亮（后端预检标记或前端粗判任一命中即可）。 */
function cardDangerous(req: {
  toolName: string;
  arguments: Record<string, unknown>;
  dangerous?: boolean;
}): boolean {
  return Boolean(req.dangerous) || isDangerous(req.toolName, req.arguments);
}

/** 简单的危险标识文案（优先展示后端预检给出的具体原因）。 */
function dangerHint(req: { toolName: string; dangerHint?: string }): string {
  if (req.dangerHint) return req.dangerHint;
  if (req.toolName === "exec_ssh") return "该命令可能造成不可逆破坏，请谨慎确认。";
  if (req.toolName === "exec_sql") return "该 SQL 会修改数据库结构或数据，请谨慎确认。";
  return "";
}

/** 是否可"加入白名单并放行"：SSH 命令类工具（复用「设置 → AI」的 SSH 命令白名单），
 *  且非危险命令（危险命令仍走逐次确认）。 */
function canWhitelist(kind: string, toolName: string, args: Record<string, unknown>): boolean {
  const isSshCommandTool =
    toolName === "exec_ssh" || toolName === "bastion_session_exec";
  return (
    kind === "ssh" &&
    isSshCommandTool &&
    !!String(args.command ?? "").trim() &&
    !isDangerous(toolName, args)
  );
}

/** 加入白名单（后端收窄为命令前缀）并放行本次执行。 */
async function whitelistAndApprove(requestId: string, command: string) {
  if (whitelistingIds.value.has(requestId)) return;
  whitelistingIds.value.add(requestId);
  try {
    // 后端返回实际写入的条目（如 `systemctl restart nginx`，不是 `systemctl`）。
    const prefix = await aiAddToWhitelist(command);
    await mcp.respond(requestId, true);
    ElMessage.success(`已把「${prefix}」加入 SSH 命令白名单并放行`);
  } catch (e) {
    ElMessage.error("加入白名单失败：" + String(e));
  } finally {
    whitelistingIds.value.delete(requestId);
  }
}

async function approve(requestId: string) {
  try {
    await mcp.respond(requestId, true);
  } catch (e) {
    ElMessage.error("确认失败：" + String(e));
  }
}

async function reject(requestId: string) {
  try {
    await mcp.respond(requestId, false);
  } catch (e) {
    ElMessage.error("拒绝失败：" + String(e));
  }
}

function toolLabel(toolName: string): string {
  if (toolName === "exec_ssh") return "执行 SSH 命令";
  if (toolName === "exec_sql") return "执行 SQL";
  if (toolName === "export_sql") return "导出 SQL 文件";
  if (toolName === "source_sql") return "执行 SQL 文件";
  if (toolName === "list_files") return "列目录";
  if (toolName === "list_machines") return "列出授权机器";
  if (toolName === "list_databases") return "列出授权数据库连接";
  if (toolName === "upload_file") return "上传文件";
  if (toolName === "download_file") return "下载文件";
  if (toolName === "bastion_create_session") return "堡垒机连接主机";
  if (toolName === "bastion_session_exec") return "堡垒机执行命令";
  if (toolName === "bastion_close_session") return "堡垒机关闭会话";
  if (toolName === "bastion_upload_file") return "堡垒机上传文件";
  if (toolName === "bastion_download_file") return "堡垒机下载文件";
  return toolName;
}

/** kind 中文标签。 */
function kindLabel(kind: string): string {
  if (kind === "db") return "DB MCP";
  if (kind === "file") return "File MCP";
  return "SSH MCP";
}
</script>

<template>
  <TransitionGroup v-if="mcp.pendingApprovals.length" name="mcp-toast" tag="div" class="mcp-toast-wrap">
    <div
      v-for="req in mcp.pendingApprovals"
      :key="req.requestId"
      class="mcp-card"
      :class="{ dangerous: cardDangerous(req) }"
    >
      <div class="card-head">
        <el-tag :type="cardDangerous(req) ? 'danger' : 'warning'" size="small" effect="dark">
          {{ kindLabel(req.kind) }} 请求
        </el-tag>
        <span class="tool-name">{{ toolLabel(req.toolName) }}</span>
        <span v-if="req.resourceName" class="resource-name">· {{ req.resourceName }}</span>
        <span v-if="req.clientName" class="client-name">来自：{{ req.clientName }}</span>
      </div>

      <div class="card-desc">{{ req.description }}</div>

      <div class="card-args">
        <div v-for="[k, v] in argEntries(req.arguments)" :key="k" class="arg-row">
          <span class="arg-key">{{ k }}</span>
          <pre class="arg-val">{{ v }}</pre>
        </div>
      </div>

      <div v-if="cardDangerous(req)" class="danger-hint">
        ⚠ {{ dangerHint(req) }}
      </div>

      <div class="card-actions">
        <el-button
          v-if="canWhitelist(req.kind, req.toolName, req.arguments)"
          size="small"
          type="success"
          plain
          :icon="'CirclePlus'"
          :loading="whitelistingIds.has(req.requestId)"
          :disabled="mcp.respondingIds.has(req.requestId)"
          @click="whitelistAndApprove(req.requestId, String(req.arguments.command ?? ''))"
        >
          加白名单并放行
        </el-button>
        <el-button
          size="small"
          :type="cardDangerous(req) ? 'danger' : 'primary'"
          :icon="'Check'"
          :disabled="mcp.respondingIds.has(req.requestId)"
          @click="approve(req.requestId)"
        >
          {{ cardDangerous(req) ? "确认执行危险操作" : "允许" }}
        </el-button>
        <el-button
          size="small"
          :icon="'Close'"
          :disabled="mcp.respondingIds.has(req.requestId)"
          @click="reject(req.requestId)"
        >
          拒绝
        </el-button>
      </div>
    </div>
  </TransitionGroup>
</template>

<style scoped lang="scss">
.mcp-toast-wrap {
  position: fixed;
  right: 20px;
  bottom: 20px;
  z-index: 3000;
  display: flex;
  flex-direction: column-reverse; /* 最新的在最下方堆叠，靠近右下角 */
  gap: 12px;
  max-width: min(380px, calc(100vw - 40px));
  /* 连续工具调用会同时弹多张卡片，限制总高并在容器内滚动，防止堆出屏幕顶部 */
  max-height: calc(100vh - 40px);
  overflow-y: auto;
  pointer-events: none;
}

.mcp-card {
  pointer-events: auto;
  background: var(--el-bg-color-overlay);
  border: 1px solid var(--el-border-color-light);
  border-left: 4px solid var(--el-color-warning);
  border-radius: var(--app-radius-md);
  padding: 12px 14px;
  box-shadow: var(--el-box-shadow-light);
  display: flex;
  flex-direction: column;
  gap: 8px;
}
.mcp-card.dangerous {
  border-left-color: var(--el-color-danger);
}

.card-head {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}
.tool-name {
  font-weight: 600;
  font-size: 13px;
  color: var(--el-text-color-primary);
}
.client-name {
  margin-left: auto;
  font-size: 11px;
  color: var(--el-text-color-secondary);
}
.resource-name {
  font-size: 12px;
  color: var(--el-text-color-secondary);
  font-weight: 500;
}

.card-desc {
  font-size: 13px;
  line-height: 1.55;
  color: var(--el-text-color-regular);
  white-space: pre-wrap;
  word-break: break-all;
  max-height: 180px;
  overflow-y: auto;
}

.card-args {
  background: var(--el-fill-color-light);
  border-radius: var(--app-radius-xs);
  padding: 6px 8px;
  display: flex;
  flex-direction: column;
  gap: 4px;
  max-height: 160px;
  overflow: auto;
}
.arg-row {
  display: flex;
  gap: 8px;
  font-size: 12px;
  align-items: flex-start;
}
.arg-key {
  color: var(--el-color-primary);
  flex-shrink: 0;
  font-weight: 500;
  min-width: 70px;
}
.arg-val {
  margin: 0;
  font-family: var(--app-font-mono);
  color: var(--el-text-color-regular);
  white-space: pre-wrap;
  word-break: break-all;
  flex: 1;
}

.danger-hint {
  font-size: 12px;
  color: var(--el-color-danger);
  background: var(--el-color-danger-light-9);
  border-radius: var(--app-radius-xs);
  padding: 4px 6px;
}

.card-actions {
  display: flex;
  gap: 8px;
  justify-content: flex-end;
}

/* 进出过渡 */
.mcp-toast-enter-active,
.mcp-toast-leave-active {
  transition: opacity 0.25s ease, transform 0.25s ease;
}
.mcp-toast-enter-from {
  opacity: 0;
  transform: translateX(40px);
}
.mcp-toast-leave-to {
  opacity: 0;
  transform: translateX(40px);
}
.mcp-toast-move {
  transition: transform 0.25s ease;
}
</style>
