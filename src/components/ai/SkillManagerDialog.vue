<!--
  SkillManagerDialog.vue — 某个 domain 的 skill 管理弹窗（AI 面板技能下拉的「管理」入口）

  列出该 domain 下所有 skill，支持：启停切换、编辑、删除。
  列表本体由 SkillList 提供（与设置页「技能」分节共用）；编辑 / 新建走
  SkillDialog，宿主逻辑在 useSkillEditor。AI 面板对话中的「总结成技能」
  不经过这里（由 AiPanel 直接打开 SkillDialog）。
-->
<script setup lang="ts">
import { computed } from "vue";
import SkillDialog from "@/components/ai/SkillDialog.vue";
import SkillList from "@/components/ai/SkillList.vue";
import { useSkillEditor } from "@/components/ai/useSkillEditor";
import { useSettingsStore } from "@/stores/settings";
import { SKILL_DOMAINS } from "@/api/types";
import type { SkillDomain } from "@/api/types";

const props = defineProps<{
  visible: boolean;
  /** 管理哪个 domain 的 skill。 */
  domain: SkillDomain;
}>();

const emit = defineEmits<{
  (e: "update:visible", v: boolean): void;
}>();

const settings = useSettingsStore();

/** 该 domain 的 skill 列表（过滤）。 */
const list = computed(() => settings.skills.filter((s) => s.domain === props.domain));

const { editingSkill, skillDialogVisible, dialogDomain, editSkill, newSkill, onSkillSaved } =
  useSkillEditor(() => props.domain);

const dialogTitle = computed(
  () =>
    `技能管理 · ${SKILL_DOMAINS.find((d) => d.value === props.domain)?.label ?? props.domain}`,
);

function close() {
  emit("update:visible", false);
}
</script>

<template>
  <el-dialog
    :model-value="visible"
    :title="dialogTitle"
    width="600px"
    append-to-body
    @update:model-value="close"
  >
    <div class="skill-list-wrap">
      <SkillList :skills="list" @edit="editSkill" />
    </div>
    <template #footer>
      <el-button :icon="'Plus'" @click="newSkill">新建技能</el-button>
      <el-button @click="close">关闭</el-button>
    </template>

    <SkillDialog
      v-model:visible="skillDialogVisible"
      :skill="editingSkill"
      :domain="dialogDomain"
      @saved="onSkillSaved"
    />
  </el-dialog>
</template>

<style scoped lang="scss">
/* 弹窗空间有限：列表超高时在弹窗内滚动 */
.skill-list-wrap {
  max-height: 400px;
  overflow-y: auto;
}
</style>
