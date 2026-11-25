<!--
  SkillList — 技能列表（设置页「技能」分节与 AI 面板的技能管理弹窗共用）。

  只负责列表本身：启停切换与删除在组件内完成（写回 settings store 并持久化）；
  编辑经 edit 事件交给调用方——SkillDialog 的宿主（分节 / 弹窗）各自持有。
  新建入口不在列表里，由调用方放在自己的工具栏 / 弹窗页脚。
-->
<script setup lang="ts">
import { ElMessage, ElMessageBox } from "element-plus";
import EmptyState from "@/components/EmptyState.vue";
import { useSettingsStore } from "@/stores/settings";
import { SKILL_DOMAINS } from "@/api/types";
import type { SkillConfig } from "@/api/types";

withDefaults(
  defineProps<{
    /** 要展示的技能；调用方已按需筛选（如按所属域）。 */
    skills: SkillConfig[];
    /** 是否显示「所属助手」列：跨域的「全部」视图用，单域视图里冗余。 */
    showDomain?: boolean;
  }>(),
  { showDomain: false },
);

const emit = defineEmits<{
  (e: "edit", skill: SkillConfig): void;
}>();

const settings = useSettingsStore();

/** 所属域的展示名（SKILL_DOMAINS 的 label）。 */
function domainLabel(domain: SkillConfig["domain"]): string {
  return SKILL_DOMAINS.find((d) => d.value === domain)?.label ?? domain;
}

function toggleEnabled(s: SkillConfig) {
  settings.toggleSkill(s.id);
  settings.save().catch(() => {});
}

async function removeSkill(s: SkillConfig) {
  try {
    await ElMessageBox.confirm(`确认删除技能「${s.title}」？`, "删除", { type: "warning" });
  } catch {
    return;
  }
  settings.removeSkill(s.id);
  await settings.save().catch(() => {});
  ElMessage.success("已删除");
}
</script>

<template>
  <div class="skill-list" :class="{ 'with-domain': showDomain }">
    <template v-if="skills.length > 0">
      <div class="skill-row skill-head">
        <div>名称</div>
        <div v-if="showDomain">所属助手</div>
        <div>内容</div>
        <div class="skill-col-state">启用</div>
        <div class="skill-col-op">操作</div>
      </div>
      <div v-for="s in skills" :key="s.id" class="skill-row">
        <div class="skill-name" :class="{ disabled: !s.enabled }" :title="s.title">
          {{ s.title }}
        </div>
        <div v-if="showDomain">
          <el-tag size="small" effect="plain">{{ domainLabel(s.domain) }}</el-tag>
        </div>
        <div class="skill-content" :title="s.content">{{ s.content }}</div>
        <div class="skill-col-state">
          <el-switch :model-value="s.enabled" size="small" @change="toggleEnabled(s)" />
        </div>
        <div class="skill-col-op">
          <el-button link size="small" title="编辑" @click="emit('edit', s)">
            <el-icon><Edit /></el-icon>
          </el-button>
          <el-button link size="small" type="danger" title="删除" @click="removeSkill(s)">
            <el-icon><Delete /></el-icon>
          </el-button>
        </div>
      </div>
    </template>
    <EmptyState
      v-else
      icon="MagicStick"
      title="暂无技能"
      description="可在 AI 助手对话中点「总结成技能」从当前对话生成，或手动新建"
    />
  </div>
</template>

<style scoped lang="scss">
/* 卡片式列表：与设置页快捷命令表同一套视觉（细边框 + 分隔线 + 整行 hover） */
.skill-list {
  border: 1px solid var(--el-border-color-lighter);
  border-radius: var(--app-radius-lg);
  background: var(--el-bg-color-overlay);
  overflow: hidden;
}
.skill-row {
  display: grid;
  grid-template-columns: minmax(140px, 240px) minmax(0, 1fr) 48px 64px;
  align-items: center;
  gap: 14px;
  padding: 9px 18px;
  transition: background-color 0.12s ease;
}
/* 「全部」视图多一列所属助手 */
.with-domain .skill-row {
  grid-template-columns: minmax(120px, 200px) 96px minmax(0, 1fr) 48px 64px;
}
.skill-row + .skill-row {
  border-top: 1px solid var(--el-border-color-lighter);
}
.skill-row:not(.skill-head):hover {
  background: var(--el-fill-color-light);
}
/* 表头行 */
.skill-head {
  padding: 8px 18px;
  background: var(--el-fill-color-lighter);
  font-size: 12px;
  font-weight: 600;
  color: var(--el-text-color-secondary);
  letter-spacing: 0.5px;
}
.skill-name {
  font-size: 13px;
  font-weight: 500;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.skill-name.disabled {
  color: var(--el-text-color-placeholder);
  text-decoration: line-through;
}
/* 内容摘要：最多两行 */
.skill-content {
  font-size: 12px;
  line-height: 1.5;
  color: var(--el-text-color-secondary);
  display: -webkit-box;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
  overflow: hidden;
}
.skill-col-state {
  justify-self: center;
}
.skill-col-op {
  display: flex;
  justify-content: flex-end;
  gap: 4px;
}
</style>
