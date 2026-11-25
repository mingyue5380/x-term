<!--
  AiAgentSection — 设置 › AI › 智能体：各助手执行工具的策略。

  原为设置页「AI 助手」标签里的 SSH / SQL 智能体与本地文件读写卡片：
  - SSH 智能体：运行模式、终端可视化、命令白名单
  - SQL 智能体：运行模式、终端可视化、SQL 执行模式
  - 本地文件读写：开关与各助手的工作目录
  除白名单需点「保存白名单」外，其余改动即时写回 settings store 并持久化。
-->
<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { ElMessage } from "element-plus";
import { open } from "@tauri-apps/plugin-dialog";
import HelpTip from "@/components/HelpTip.vue";
import { setWorkspaceDir } from "@/api/ai";
import { aiDefaultCommandWhitelist } from "@/api/db";
import { useSettingsStore } from "@/stores/settings";
import { errorMessage } from "@/utils/error";
import { RUN_MODE_OPTIONS, SQL_MODE_OPTIONS } from "@/api/types";
import type { ToolRunMode } from "@/api/types";

const settings = useSettingsStore();

// --- SSH 智能体：命令白名单编辑 -------------------------------------------
// 用多行文本编辑：每行一个命令前缀。点「保存白名单」时同步到 settings store。
const whitelistText = ref("");

/**
 * 把 store 里的白名单同步到 textarea（每行一条）。
 *
 * 跟随 settings.loaded 而不是在 onMounted 里赋值一次：本组件是设置页的子组件，
 * 先于父组件挂载，而 store 由父组件的 onMounted 异步加载——挂载那一刻读到的
 * 可能还是空列表。只在加载完成的那一刻同步，之后的编辑（含未保存的修改）
 * 不会被其它开关触发的保存覆盖。
 */
watch(
  () => settings.loaded,
  (loaded) => {
    if (loaded) whitelistText.value = settings.sshAgent.commandWhitelist.join("\n");
  },
  { immediate: true },
);

/** SSH 开关（运行模式/终端可视化）切换后立即保存。 */
async function saveSshSwitches() {
  try {
    await settings.save();
  } catch (e: unknown) {
    ElMessage.error("保存失败：" + String(e));
  }
}

/** 把 SSH 白名单 textarea 文本同步到 store（去空行/去空白）。 */
async function saveWhitelist() {
  const list = whitelistText.value
    .split(/\r?\n/)
    .map((s) => s.trim())
    .filter((s) => s.length > 0);
  settings.sshAgent.commandWhitelist = list;
  try {
    await settings.save();
    ElMessage.success(`已保存 SSH 白名单（${list.length} 条）`);
  } catch (e: unknown) {
    ElMessage.error("保存失败：" + String(e));
  }
}

/** 恢复内置默认 SSH 白名单（唯一来源在后端，避免前后端默认值漂移）。 */
async function resetWhitelist() {
  try {
    const defaults = await aiDefaultCommandWhitelist();
    whitelistText.value = defaults.join("\n");
  } catch (e: unknown) {
    ElMessage.error("读取默认白名单失败：" + errorMessage(e));
  }
}

// --- SQL 智能体：执行模式开关 --------------------------------------------
/** SQL 开关（模式/运行模式/可视化）切换后立即保存。 */
async function saveSqlSwitches() {
  try {
    await settings.save();
  } catch (e: unknown) {
    ElMessage.error("保存失败：" + String(e));
  }
}

/** 运行模式针对各智能体的说明文案（下拉下方显示当前模式的具体行为）。 */
function runModeDesc(mode: ToolRunMode, agent: "ssh" | "sql"): string {
  const map: Record<string, Record<ToolRunMode, string>> = {
    ssh: {
      manual: "所有命令执行都需人工确认，批准后才执行。",
      auto: "所有命令自动执行（含 rm/mkfs/dd 等危险命令），完全无人值守，风险自负。",
      whitelist:
        "命令落在白名单内且非危险时免确认直接执行，其余（含危险命令）弹人工确认。",
    },
    sql: {
      manual: "所有 SQL 都需人工确认，批准后才执行。",
      auto: "所有 SQL 自动执行（含 DROP/TRUNCATE 等危险语句），完全无人值守，风险自负。",
      whitelist:
        "只读查询（SELECT/SHOW/EXPLAIN 等）免确认直接执行，写操作与危险语句弹人工确认。",
    },
  };
  return map[agent][mode];
}

/** 运行模式 / SQL 模式当前值的说明（悬浮帮助，随选择动态变化）。 */
const sshRunModeHint = computed(() => runModeDesc(settings.sshAgent.runMode, "ssh"));
const sqlRunModeHint = computed(() => runModeDesc(settings.sqlAgent.runMode, "sql"));
const sqlModeHint = computed(
  () => SQL_MODE_OPTIONS.find((o) => o.value === settings.sqlAgent.sqlMode)?.desc ?? "",
);

// --- 本地文件读写：开关 + 工作目录 ----------------------------------------
/** 文件读写开关切换后立即保存。 */
async function saveFileAccessSwitch() {
  try {
    await settings.save();
    ElMessage.success(
      settings.fileAccess.enabled ? "已启用本地文件读写" : "已关闭本地文件读写"
    );
  } catch (e: unknown) {
    ElMessage.error("保存失败：" + String(e));
  }
}

/** 为某个助手域选择工作目录（弹系统目录选择器）。 */
async function pickWorkspaceDir(domain: "ssh" | "db") {
  const picked = await open({
    title: `选择${domain === "ssh" ? "终端助手" : "数据库助手"}工作目录`,
    directory: true,
    multiple: false,
  });
  if (typeof picked !== "string" || !picked) return; // 用户取消
  try {
    await setWorkspaceDir(domain, picked);
    // 回写本地 store 并持久化（settings.json 由后端写入，这里同步前端状态）。
    settings.fileAccess.workspaceDirs = {
      ...settings.fileAccess.workspaceDirs,
      [domain]: picked,
    };
    await settings.save();
    ElMessage.success("工作目录已设置");
  } catch (e: unknown) {
    ElMessage.error("设置失败：" + String(e));
  }
}

/** 清除某个助手域的工作目录。 */
async function clearWorkspaceDir(domain: "ssh" | "db") {
  try {
    await setWorkspaceDir(domain, "");
    const dirs = { ...settings.fileAccess.workspaceDirs };
    delete dirs[domain];
    settings.fileAccess.workspaceDirs = dirs;
    await settings.save();
    ElMessage.success("已清除工作目录");
  } catch (e: unknown) {
    ElMessage.error("清除失败：" + String(e));
  }
}
</script>

<template>
  <div class="ai-agent-section">
    <div class="card-grid">
      <!-- SSH 智能体配置 -->
      <div class="form-card">
        <div class="card-title">
          <HelpTip content="控制 AI 在 SSH 终端上执行命令的行为：运行模式、白名单、可视化。">SSH 智能体（终端命令执行）</HelpTip>
        </div>
        <div class="switch-row">
          <div class="switch-label">
            <div>
              <HelpTip :content="sshRunModeHint">运行模式</HelpTip>
            </div>
          </div>
          <el-select
            v-model="settings.sshAgent.runMode"
            style="width: 140px"
            @change="saveSshSwitches"
          >
            <el-option
              v-for="opt in RUN_MODE_OPTIONS"
              :key="opt.value"
              :label="opt.label"
              :value="opt.value"
            />
          </el-select>
        </div>
        <div class="switch-row">
          <div class="switch-label">
            <div>
              <HelpTip content="开启后，AI 执行的命令会写入活动终端，命令和输出实时显示在终端窗口（像 AI 在终端里敲命令）。关闭则走后台独立执行，输出只在 AI 面板。">终端可视化执行</HelpTip>
            </div>
          </div>
          <el-switch v-model="settings.sshAgent.terminalVisualization" @change="saveSshSwitches" />
        </div>
        <div class="card-title sub">
          <HelpTip content="允许 AI 在服务器上免确认执行的命令前缀（每行一条）。">命令白名单</HelpTip>
        </div>
        <!-- 安全规则：保持直接展示，不收进 tooltip -->
        <div class="card-desc warn">
          含元字符（<code>; &amp; | &gt; &lt; ` $()</code>）的命令 永不算白名单内——防止 <code>ls; rm -rf /</code> 绕过
        </div>
        <div class="card-desc warn">
          涉及 <code>.ssh</code>、<code>/etc/shadow</code>、云凭据等敏感路径的命令 永不算白名单内——防止凭据被读进 AI 上下文；危险命令（如 <code>rm -rf /</code>）同样仍需每次确认
        </div>
        <el-input
          v-model="whitelistText"
          type="textarea"
          :autosize="{ minRows: 6, maxRows: 16 }"
          placeholder="每行一个命令前缀，例如：&#10;df&#10;free&#10;ps&#10;systemctl status"
          style="margin-top: 8px"
        />
        <div class="table-actions">
          <el-button type="primary" @click="saveWhitelist">保存白名单</el-button>
          <el-button @click="resetWhitelist">恢复默认</el-button>
        </div>
      </div>

      <!-- SQL 智能体配置 -->
      <div class="form-card">
        <div class="card-title">
          <HelpTip content="控制 AI 在数据库（MySQL / PostgreSQL）上执行 SQL 的行为：执行模式与运行模式。">SQL 智能体（数据库语句执行）</HelpTip>
        </div>
        <div class="switch-row">
          <div class="switch-label">
            <div>
              <HelpTip :content="sqlRunModeHint">运行模式</HelpTip>
            </div>
          </div>
          <el-select
            v-model="settings.sqlAgent.runMode"
            style="width: 140px"
            @change="saveSqlSwitches"
          >
            <el-option
              v-for="opt in RUN_MODE_OPTIONS"
              :key="opt.value"
              :label="opt.label"
              :value="opt.value"
            />
          </el-select>
        </div>
        <div class="switch-row">
          <div class="switch-label">
            <div>
              <HelpTip content="开启后，AI 执行的 SQL 及其结果回显到 SQL 控制台（命令行模式），就像你手动执行一样。关闭则结果只在 AI 面板。与终端助手的可视化独立设置。">终端可视化执行</HelpTip>
            </div>
          </div>
          <el-switch v-model="settings.sqlAgent.terminalVisualization" @change="saveSqlSwitches" />
        </div>
        <div class="switch-row">
          <div class="switch-label">
            <div>
              <HelpTip :content="sqlModeHint">SQL 执行模式</HelpTip>
            </div>
          </div>
          <el-select
            v-model="settings.sqlAgent.sqlMode"
            style="width: 140px"
            @change="saveSqlSwitches"
          >
            <el-option
              v-for="opt in SQL_MODE_OPTIONS"
              :key="opt.value"
              :label="opt.label"
              :value="opt.value"
            />
          </el-select>
        </div>
      </div>
    </div>

    <!-- 本地文件读写 -->
    <div class="form-card">
      <div class="card-title">
        <HelpTip content="开启后，AI 可在各助手的工作目录内自动读写文件（读取数据文件、导出查询结果为 CSV/SQL 等）。AI 只能访问工作目录及子目录（沙箱），写文件覆盖已有文件仍需人工确认。关闭时 AI 无法访问本地文件。">本地文件读写</HelpTip>
      </div>
      <div class="switch-row">
        <div class="switch-label">
          <div>
            <HelpTip content="关闭时 AI 行为与之前完全一致。">启用本地文件读写</HelpTip>
          </div>
        </div>
        <el-switch v-model="settings.fileAccess.enabled" @change="saveFileAccessSwitch" />
      </div>
      <template v-if="settings.fileAccess.enabled">
        <div
          v-for="d in (['ssh', 'db'] as const)"
          :key="d"
          class="workspace-row"
        >
          <div class="switch-label">
            <div>
              <HelpTip content="AI 读写文件的根目录（可读写其子目录）。未设置时 AI 无法使用文件工具。">{{ d === "ssh" ? "终端助手" : "数据库助手" }}工作目录</HelpTip>
            </div>
          </div>
          <div class="workspace-picker">
            <el-tag
              class="workspace-path"
              :type="settings.fileAccess.workspaceDirs[d] ? 'info' : 'warning'"
              effect="plain"
              :closable="!!settings.fileAccess.workspaceDirs[d]"
              :close-icon="'Delete'"
              @close="clearWorkspaceDir(d)"
            >
              <span class="path-text">{{ settings.fileAccess.workspaceDirs[d] ?? "未设置" }}</span>
            </el-tag>
            <el-button size="small" :icon="'Folder'" @click="pickWorkspaceDir(d)">
              {{ settings.fileAccess.workspaceDirs[d] ? "更改" : "选择目录" }}
            </el-button>
          </div>
        </div>
      </template>
    </div>
  </div>
</template>

<style scoped lang="scss">
@use "../../styles/settings-form";

/* 本地文件读写：工作目录选择行 */
.workspace-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  padding: 10px 0;
  border-top: 1px solid var(--el-border-color-lighter);
}
.workspace-picker {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-shrink: 0;
  max-width: 55%;
}
.workspace-path {
  max-width: 320px;
  font-family: var(--app-font-mono);
  font-size: 12px;
}
/* el-tag 是 inline-flex，text-overflow 在它身上不生效；截断放到内部 span。
   限宽 300px 为关闭按钮留空间。 */
.workspace-path .path-text {
  display: block;
  max-width: 300px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
</style>
