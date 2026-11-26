<!--
  SkillsSection — 设置 › AI › 技能：全部助手技能的统一管理入口。

  两类技能：
  - 本地技能目录（Agent Skills 格式，与 Claude Code 的技能目录通用）：在本卡片里
    配置目录，后端扫描出技能清单（名称 + 描述）。智能体据此用 load_skill 按需
    加载，AI 面板的技能下拉里也能直接勾选。
  - 对话总结技能：AI 面板里的技能下拉只看得到当前助手域的技能，这里可跨域查看：
    按所属助手筛选、启停、编辑、删除、新建。列表由 SkillList 提供，与 AI 面板的
    技能管理弹窗共用同一份实现。
-->
<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { ElMessage } from "element-plus";
import { open } from "@tauri-apps/plugin-dialog";
import HelpTip from "@/components/HelpTip.vue";
import SkillDialog from "@/components/ai/SkillDialog.vue";
import SkillList from "@/components/ai/SkillList.vue";
import { useSkillEditor } from "@/components/ai/useSkillEditor";
import { useSettingsStore } from "@/stores/settings";
import { errorMessage } from "@/utils/error";
import { SKILL_DOMAINS } from "@/api/types";
import type { SkillDomain } from "@/api/types";

const settings = useSettingsStore();

// --- 本地技能目录 ---------------------------------------------------------
/** 目录输入框的值：回车 / 失焦时才写回设置并保存（跟随 store，别的窗口改了也同步）。 */
const dirInput = ref("");
watch(
  () => settings.localSkillsDir,
  (dir) => {
    dirInput.value = dir;
  },
  { immediate: true },
);

/** 保存技能目录（传空串清除）。保存后由 settings store 自动重新扫描。 */
async function applyDir(value: string) {
  const dir = value.trim();
  dirInput.value = dir;
  if (dir === settings.localSkillsDir) return;
  settings.localSkillsDir = dir;
  try {
    await settings.save();
  } catch (e: unknown) {
    ElMessage.error("保存失败：" + errorMessage(e));
  }
}

/** 弹系统目录选择器选技能目录。 */
async function pickDir() {
  const picked = await open({
    title: "选择本地技能目录",
    directory: true,
    multiple: false,
  });
  if (typeof picked !== "string" || !picked) return; // 用户取消
  await applyDir(picked);
}

/** 扫描状态（目录输入框下方那一行）。 */
const scanStatus = computed<{ text: string; error: boolean }>(() => {
  if (!settings.localSkillsDir) {
    return { text: "未配置。配置后，AI 智能体可以按需加载目录下的技能。", error: false };
  }
  if (settings.localSkillsScanning) return { text: "正在扫描…", error: false };
  if (settings.localSkillsError) return { text: settings.localSkillsError, error: true };
  const count = settings.localSkills.length;
  return {
    text: count > 0 ? `已发现 ${count} 个技能` : "没有找到技能：每个技能是一个含 SKILL.md 的目录",
    error: false,
  };
});

/** 「注入技能目录」开关切换后立即保存。 */
async function saveCatalogSwitch() {
  try {
    await settings.save();
  } catch (e: unknown) {
    ElMessage.error("保存失败：" + errorMessage(e));
  }
}

/** 本地技能列表的搜索词（按名称 / 描述过滤）。 */
const query = ref("");
const filteredLocal = computed(() => {
  const q = query.value.trim().toLowerCase();
  if (!q) return settings.localSkills;
  return settings.localSkills.filter(
    (s) => s.name.toLowerCase().includes(q) || s.description.toLowerCase().includes(q),
  );
});
const warningsOpen = ref(false);

// --- 对话总结技能 ---------------------------------------------------------
/** 域筛选：all = 全部助手。 */
const filter = ref<SkillDomain | "all">("all");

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
    <!-- 本地技能目录 -->
    <div class="form-card">
      <div class="card-title">
        <HelpTip
          content="加载本地的技能库（Agent Skills 格式，与 Claude Code 的技能目录通用）：每个技能是一个含 SKILL.md 的目录，SKILL.md 开头用 frontmatter 声明 name / description。可直接选技能集合仓库的根目录（如 sec-audit-skills）。内置 AI 助手与 MCP 服务端（Claude Desktop、Cursor 等外部客户端）共用这份技能库，MCP 侧可在各实例的「暴露本地技能」开关单独关闭。技能正文会进入模型上下文，请只使用可信来源的技能库。技能文件有增删改后点「重新扫描」刷新清单。"
        >
          本地技能目录
        </HelpTip>
      </div>
      <div class="local-dir-row">
        <el-input
          v-model="dirInput"
          class="local-dir-input"
          placeholder="选择或输入技能目录，如 D:\code-skills\sec-audit-skills、~/.claude/skills"
          clearable
          spellcheck="false"
          @change="applyDir"
        />
        <el-button :icon="'Folder'" @click="pickDir">选择目录</el-button>
        <el-button
          v-if="settings.localSkillsDir"
          :icon="'Refresh'"
          :loading="settings.localSkillsScanning"
          title="重新扫描技能目录（技能文件有增删改时使用）"
          @click="settings.scanLocalSkills()"
        >
          重新扫描
        </el-button>
      </div>
      <div class="local-dir-status" :class="{ 'is-error': scanStatus.error }">
        {{ scanStatus.text }}
        <el-link
          v-if="settings.localSkillsWarnings.length > 0"
          class="local-warnings-toggle"
          type="warning"
          underline="never"
          @click="warningsOpen = !warningsOpen"
        >
          {{ warningsOpen ? "收起提示" : `${settings.localSkillsWarnings.length} 条提示` }}
        </el-link>
      </div>
      <ul v-if="warningsOpen && settings.localSkillsWarnings.length > 0" class="local-warnings">
        <li v-for="(w, i) in settings.localSkillsWarnings" :key="i">{{ w }}</li>
      </ul>
      <div class="switch-row">
        <div class="switch-label">
          <div>
            <HelpTip
              content="开启后，智能体每次请求都会带上全部本地技能的名称与描述（技能很多时约占数千 token），模型据此判断该加载哪个技能，再用 load_skill 按需读取正文。关闭后，只有你在 AI 面板里点「+」手动勾选的本地技能会生效。"
            >
              把技能目录（名称 + 描述）注入智能体提示词
            </HelpTip>
          </div>
        </div>
        <el-switch
          v-model="settings.localSkillsCatalog"
          :disabled="!settings.localSkillsDir"
          @change="saveCatalogSwitch"
        />
      </div>
      <template v-if="settings.localSkills.length > 0">
        <el-input
          v-model="query"
          class="local-skill-search"
          size="small"
          clearable
          placeholder="搜索技能（名称 / 描述）"
          :prefix-icon="'Search'"
        />
        <div class="local-skill-list">
          <div v-for="s in filteredLocal" :key="s.name" class="local-skill-row">
            <div class="local-skill-name" :title="s.relDir || '（根目录）'">{{ s.name }}</div>
            <div class="local-skill-desc" :title="s.description">
              {{ s.description || "（无描述）" }}
            </div>
          </div>
          <div v-if="filteredLocal.length === 0" class="local-skill-empty">
            没有匹配的技能
          </div>
        </div>
      </template>
    </div>

    <!-- 对话总结技能 -->
    <div class="form-card no-pad">
      <div class="table-head">
        <div class="table-head-left">
          <span class="list-caption">对话总结技能</span>
          <el-radio-group v-model="filter" size="small">
            <el-radio-button value="all">全部</el-radio-button>
            <el-radio-button v-for="d in SKILL_DOMAINS" :key="d.value" :value="d.value">
              {{ d.label }}
            </el-radio-button>
          </el-radio-group>
        </div>
        <el-button size="small" type="primary" plain :icon="'Plus'" @click="createSkill">
          新建技能
        </el-button>
      </div>
      <SkillList :skills="filtered" :show-domain="filter === 'all'" @edit="editSkill" />

      <SkillDialog
        v-model:visible="skillDialogVisible"
        :skill="editingSkill"
        :domain="dialogDomain"
        :pick-domain="filter === 'all'"
        @saved="onSkillSaved"
      />
    </div>
  </div>
</template>

<style scoped lang="scss">
@use "./settings-form";

/* 卡片头部：域筛选 + 新建按钮 */
.table-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 10px 16px;
  border-bottom: 1px solid var(--el-border-color-lighter);
}
.table-head-left {
  display: flex;
  align-items: center;
  gap: 12px;
  min-width: 0;
}
.list-caption {
  font-size: 13px;
  font-weight: 600;
  white-space: nowrap;
}

/* 本地技能目录：目录输入 + 扫描状态 + 技能清单 */
.local-dir-row {
  display: flex;
  align-items: center;
  gap: 8px;
}
.local-dir-input {
  flex: 1;
  min-width: 0;
  :deep(.el-input__inner) {
    font-family: var(--app-font-mono);
    font-size: 12px;
  }
}
.local-dir-status {
  margin-top: 8px;
  font-size: 12px;
  line-height: 1.6;
  color: var(--el-text-color-secondary);
  &.is-error {
    color: var(--el-color-danger);
  }
}
.local-warnings-toggle {
  margin-left: 8px;
  font-size: 12px;
  vertical-align: baseline;
}
.local-warnings {
  margin: 2px 0 0;
  padding-left: 18px;
  font-size: 12px;
  line-height: 1.6;
  color: var(--el-color-warning);
}
.local-skill-search {
  margin-top: 6px;
}
.local-skill-list {
  max-height: 320px;
  margin-top: 8px;
  overflow-y: auto;
  border: 1px solid var(--el-border-color-lighter);
  border-radius: var(--app-radius-lg);
}
.local-skill-row {
  display: grid;
  grid-template-columns: minmax(160px, 280px) minmax(0, 1fr);
  gap: 14px;
  padding: 7px 14px;
  font-size: 12px;
  & + & {
    border-top: 1px solid var(--el-border-color-lighter);
  }
}
.local-skill-name {
  font-family: var(--app-font-mono);
  font-weight: 500;
  overflow-wrap: anywhere;
}
.local-skill-desc {
  line-height: 1.5;
  color: var(--el-text-color-secondary);
  display: -webkit-box;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
  overflow: hidden;
}
.local-skill-empty {
  padding: 12px 14px;
  font-size: 12px;
  color: var(--el-text-color-placeholder);
}
</style>
