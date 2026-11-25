<!--
  SkillsSection — 设置 › AI › 技能：全部助手技能的统一管理入口。

  AI 面板里的技能下拉只看得到当前助手域的技能，这里可跨域查看：按所属助手
  筛选、启停、编辑、删除、新建。列表由 SkillList 提供，与 AI 面板的技能管理
  弹窗共用同一份实现。
-->
<script setup lang="ts">
import { computed, ref } from "vue";
import SkillDialog from "@/components/SkillDialog.vue";
import SkillList from "@/components/SkillList.vue";
import { useSkillEditor } from "@/composables/useSkillEditor";
import { useSettingsStore } from "@/stores/settings";
import { SKILL_DOMAINS } from "@/api/types";
import type { SkillDomain } from "@/api/types";

/** 域筛选：all = 全部助手。 */
const filter = ref<SkillDomain | "all">("all");

const settings = useSettingsStore();
const filtered = computed(() =>
  filter.value === "all"
    ? settings.skills
    : settings.skills.filter((s) => s.domain === filter.value),
);

/** 新建技能的所属域：跟随当前筛选；「全部」视图下作为弹窗里的默认项。 */
const newDomain = ref<SkillDomain>("ssh");

const { editingSkill, skillDialogVisible, dialogDomain, editSkill, newSkill, onSkillSaved } =
  useSkillEditor(() => newDomain.value);

function createSkill() {
  if (filter.value !== "all") newDomain.value = filter.value;
  newSkill();
}
</script>

<template>
  <div class="skills-section">
    <div class="form-card no-pad">
      <div class="table-head">
        <el-radio-group v-model="filter" size="small">
          <el-radio-button value="all">全部</el-radio-button>
          <el-radio-button v-for="d in SKILL_DOMAINS" :key="d.value" :value="d.value">
            {{ d.label }}
          </el-radio-button>
        </el-radio-group>
        <el-button size="small" type="primary" plain :icon="'Plus'" @click="createSkill">
          新建技能
        </el-button>
      </div>
      <SkillList :skills="filtered" :show-domain="filter === 'all'" @edit="editSkill" />
    </div>

    <SkillDialog
      v-model:visible="skillDialogVisible"
      :skill="editingSkill"
      :domain="dialogDomain"
      :pick-domain="filter === 'all'"
      @saved="onSkillSaved"
    />
  </div>
</template>

<style scoped lang="scss">
@use "../../styles/settings-form";

/* 卡片头部：域筛选 + 新建按钮 */
.table-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 10px 16px;
  border-bottom: 1px solid var(--el-border-color-lighter);
}
</style>
