<!--
  McpClientSection — 设置 › AI › MCP 客户端（预留分节，功能尚未实现）。

  MCP 客户端指内置 AI 助手连接外部 MCP 服务器、调用其提供的工具；现有能力是
  反方向的 MCP 服务端（McpView，导航栏「MCP」页）。这里先占住导航位并说明
  两者的区别，功能落地时在本组件内实现配置界面。
-->
<script setup lang="ts">
import { useRouter } from "vue-router";
import EmptyState from "@/components/EmptyState.vue";

const router = useRouter();
</script>

<template>
  <div class="mcp-client-section">
    <div class="form-card">
      <EmptyState
        icon="Link"
        size="lg"
        title="MCP 客户端暂未开放"
        description="MCP 客户端用于让内置 AI 助手连接外部 MCP 服务器、调用它们提供的工具。目前已支持的是 MCP 服务端：把 X-Term 的 SSH / 数据库能力开放给 Claude Desktop、Cursor 等外部 AI 客户端。"
      >
        <el-button :icon="'Link'" @click="router.push({ name: 'mcp' })">前往 MCP 服务端</el-button>
      </EmptyState>
    </div>
  </div>
</template>

<style scoped lang="scss">
@use "../../styles/settings-form";
</style>
