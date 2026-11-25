<!--
  NetworkView.vue — 网络工具页（原「转发」菜单）

  三个 Tab：
  - 端口转发：原 ForwardView 主体（ForwardRulesPanel）
  - 端口扫描：本机 TCP 扫描 / 经 SSH 会话扫描
  - 抓包：SSH 远程 tcpdump，实时摘要 + 本地 pcap
-->
<script setup lang="ts">
import { ref, watch } from "vue";
import PageHeader from "@/components/PageHeader.vue";
import ForwardRulesPanel from "@/views/network/ForwardRulesPanel.vue";
import PortScanPanel from "@/views/network/PortScanPanel.vue";
import PacketCapturePanel from "@/views/network/PacketCapturePanel.vue";

defineOptions({ name: "NetworkView" });

type TabKey = "forward" | "scan" | "capture";
const TAB_KEY = "xterm.network.tab";

function initialTab(): TabKey {
  const saved = localStorage.getItem(TAB_KEY);
  return saved === "scan" || saved === "capture" ? saved : "forward";
}

const activeTab = ref<TabKey>(initialTab());
watch(activeTab, (v) => {
  try {
    localStorage.setItem(TAB_KEY, v);
  } catch {
    /* localStorage 不可用不影响功能 */
  }
});
</script>

<template>
  <div class="network-view">
    <PageHeader
      title="网络"
      subtitle="端口转发、端口扫描与远程抓包"
      icon="Connection"
      inline-subtitle
    />

    <el-tabs v-model="activeTab" class="network-tabs">
      <el-tab-pane label="端口转发" name="forward" lazy>
        <ForwardRulesPanel />
      </el-tab-pane>
      <el-tab-pane label="端口扫描" name="scan" lazy>
        <PortScanPanel />
      </el-tab-pane>
      <el-tab-pane label="抓包" name="capture" lazy>
        <PacketCapturePanel />
      </el-tab-pane>
    </el-tabs>
  </div>
</template>

<style scoped lang="scss">
.network-view {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
  overflow: hidden;
  background: var(--el-bg-color-page);
  box-sizing: border-box;
}

.network-tabs {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
  padding: 0 20px;
}

.network-tabs :deep(.el-tabs__header) {
  margin: 0 0 8px;
  flex-shrink: 0;
}

.network-tabs :deep(.el-tabs__content) {
  flex: 1;
  min-height: 0;
  overflow: hidden;
}

.network-tabs :deep(.el-tab-pane) {
  height: 100%;
  min-height: 0;
}
</style>
