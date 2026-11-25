<!--
  AuditView — 日志审计页（主导航「审计」）。

  两个标签：
  - 操作记录：结构化的审计事件（AI 工具调用 / MCP 调用 / 终端命令 / SQL 执行 /
    安全事件），存 SQLite 的 audit_events 表；
  - 会话日志：终端输出日志文件的浏览（只读）。

  审计是查询界面而不是偏好设置，所以独立成页；记录范围、保留天数在
  「设置 › 安全 › 日志审计」里。
-->
<script setup lang="ts">
import { ref, watch } from "vue";
import PageHeader from "@/components/PageHeader.vue";
import AuditEventsPanel from "@/components/audit/AuditEventsPanel.vue";
import SessionLogsPanel from "@/components/audit/SessionLogsPanel.vue";

defineOptions({ name: "AuditView" });

type AuditTab = "events" | "logs";

const TAB_KEY = "xterm.audit.tab";

function initialTab(): AuditTab {
  try {
    return localStorage.getItem(TAB_KEY) === "logs" ? "logs" : "events";
  } catch {
    return "events";
  }
}

const activeTab = ref<AuditTab>(initialTab());
watch(activeTab, (v) => {
  try {
    localStorage.setItem(TAB_KEY, v);
  } catch {
    /* localStorage 不可用不影响功能 */
  }
});
</script>

<template>
  <div class="audit-view">
    <PageHeader
      title="日志审计"
      subtitle="谁在什么时候做了什么"
      icon="Tickets"
      inline-subtitle
    />

    <el-tabs v-model="activeTab" class="audit-tabs">
      <!-- 两个面板都带自动刷新：把「当前是否显示」告诉它们，停在另一个标签上时不轮询。 -->
      <el-tab-pane label="操作记录" name="events" lazy>
        <AuditEventsPanel :active="activeTab === 'events'" />
      </el-tab-pane>
      <el-tab-pane label="会话日志" name="logs" lazy>
        <SessionLogsPanel :active="activeTab === 'logs'" />
      </el-tab-pane>
    </el-tabs>
  </div>
</template>

<style scoped lang="scss">
.audit-view {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
  overflow: hidden;
  background: var(--el-bg-color-page);
  box-sizing: border-box;
}

.audit-tabs {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
  padding: 0 20px;
}

.audit-tabs :deep(.el-tabs__header) {
  margin: 0 0 10px;
  flex-shrink: 0;
}
.audit-tabs :deep(.el-tabs__content) {
  flex: 1;
  min-height: 0;
  overflow: hidden;
}
.audit-tabs :deep(.el-tab-pane) {
  height: 100%;
  min-height: 0;
}
</style>
