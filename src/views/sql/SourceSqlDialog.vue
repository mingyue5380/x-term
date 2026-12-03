<!--
  SourceSqlDialog.vue — 执行（source）本地 SQL 文件。

  流程：选文件 → 后端预检（语句数 / 危险语句 / 只读模式是否放行，不执行任何语句）
  → 用户确认 → 在同一条独占连接上逐条执行（可中途停止）→ 展示结果。
  首条出错的语句即停止，之前执行的语句不会回滚——对话框里会明确提示。
  后端引擎与 DB MCP 的 source_sql 共用（commands::db::db_source_sql_file →
  database::sqlfile）。
-->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { ElMessage, ElMessageBox } from "element-plus";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { formatDuration } from "@/api/audit";
import {
  dbCancelSqlFile,
  dbCheckSqlFile,
  dbSourceSqlFile,
  type DbSourceSqlSummary,
  type DbSqlFileCheck,
} from "@/api/db";
import type { DbFileProgressEvent } from "@/api/types";
import { errorMessage } from "@/utils/error";
import { formatSize } from "@/utils/format";

const props = defineProps<{
  visible: boolean;
  connId: string | null;
  /** 当前标签是否只读模式（后端据此整份复核）。 */
  readOnly: boolean;
}>();

const emit = defineEmits<{
  (e: "update:visible", v: boolean): void;
  (e: "finished", summary: DbSourceSqlSummary, path: string): void;
}>();

const path = ref("");
const checking = ref(false);
/** 预检结果（null = 还没有可执行的文件）。 */
const check = ref<DbSqlFileCheck | null>(null);
const checkError = ref("");
const running = ref(false);
/** 已点「停止」，等后端当前语句收尾。 */
const stopping = ref(false);
const progress = ref({ done: 0, total: 0, affected: 0 });
const result = ref<DbSourceSqlSummary | null>(null);
const runError = ref("");

const percent = computed(() => {
  const p = progress.value;
  return p.total > 0 ? Math.min(100, Math.round((p.done / p.total) * 100)) : 0;
});

/** 只读模式下文件里有不被允许的语句：不能执行，提示先切到读写。 */
const blockedByReadOnly = computed(() => props.readOnly && !!check.value?.readOnlyBlocked);

const canRun = computed(
  () =>
    !!props.connId &&
    !!check.value &&
    check.value.statementCount > 0 &&
    !blockedByReadOnly.value,
);

function reset(): void {
  path.value = "";
  check.value = null;
  checkError.value = "";
  running.value = false;
  stopping.value = false;
  progress.value = { done: 0, total: 0, affected: 0 };
  result.value = null;
  runError.value = "";
}

// 每次打开都从选文件开始。
watch(
  () => props.visible,
  (v) => {
    if (v) reset();
  },
);

// 进度：只认本连接上的 source 事件。
let unlisten: UnlistenFn | null = null;
onMounted(async () => {
  try {
    unlisten = await listen<DbFileProgressEvent>("db:file_progress", (e) => {
      if (e.payload.op !== "source") return;
      if (props.connId && e.payload.connId === props.connId) {
        progress.value = {
          done: e.payload.done,
          total: e.payload.total,
          affected: e.payload.affected,
        };
      }
    });
  } catch {
    /* 监听失败只影响进度显示 */
  }
});
onBeforeUnmount(() => {
  unlisten?.();
  unlisten = null;
});

async function pickFile(): Promise<void> {
  const connId = props.connId;
  if (!connId || running.value || checking.value) return;
  const picked = await open({
    multiple: false,
    title: "选择要执行的 SQL 文件",
    filters: [{ name: "SQL 文件", extensions: ["sql", "txt"] }],
  });
  if (typeof picked !== "string" || !picked) return;
  reset();
  path.value = picked;
  checking.value = true;
  try {
    check.value = await dbCheckSqlFile(connId, picked);
  } catch (e) {
    checkError.value = errorMessage(e);
  } finally {
    checking.value = false;
  }
}

async function execute(): Promise<void> {
  const connId = props.connId;
  const c = check.value;
  if (!connId || !c || !path.value || running.value) return;
  if (c.dangerCount > 0) {
    const first = c.dangers[0]?.reason ?? "DROP / TRUNCATE 等";
    try {
      await ElMessageBox.confirm(
        `文件里有 ${c.dangerCount} 条危险语句（${first}${c.dangerCount > 1 ? " 等" : ""}），执行后无法恢复。确定继续吗？`,
        "执行 SQL 文件",
        { type: "warning", confirmButtonText: "执行", cancelButtonText: "取消" },
      );
    } catch {
      return;
    }
  }
  running.value = true;
  stopping.value = false;
  runError.value = "";
  result.value = null;
  progress.value = { done: 0, total: c.statementCount, affected: 0 };
  try {
    const summary = await dbSourceSqlFile(connId, path.value, props.readOnly);
    result.value = summary;
    if (summary.failure) {
      ElMessage.error(`第 ${summary.failure.index + 1} 条语句执行失败，已停止（之前的语句不会回滚）`);
    } else if (summary.cancelled) {
      ElMessage.warning("已停止执行 SQL 文件");
    } else {
      ElMessage.success(
        `执行完成：${summary.statementCount} 条语句，影响 ${summary.affected} 行，用时 ${formatDuration(summary.elapsedMs)}`,
      );
    }
    emit("finished", summary, path.value);
  } catch (e) {
    runError.value = errorMessage(e);
  } finally {
    running.value = false;
  }
}

async function stop(): Promise<void> {
  if (!props.connId || stopping.value) return;
  stopping.value = true;
  try {
    await dbCancelSqlFile(props.connId);
  } catch (e) {
    ElMessage.error("停止失败：" + errorMessage(e));
    stopping.value = false;
  }
}
</script>

<template>
  <el-dialog
    :model-value="visible"
    title="执行 SQL 文件"
    width="580px"
    :close-on-click-modal="false"
    :close-on-press-escape="!running"
    :show-close="!running"
    append-to-body
    @update:model-value="emit('update:visible', $event)"
  >
    <div class="source-body">
      <!-- 第一步：选文件 -->
      <div class="file-row">
        <el-input
          :model-value="path"
          readonly
          placeholder="选择要执行的 .sql 文件"
          class="file-input"
          @click="pickFile"
        />
        <el-button :icon="'FolderOpened'" :disabled="running || checking" @click="pickFile">
          {{ path ? "换一个" : "选择文件…" }}
        </el-button>
      </div>

      <div v-if="checking" class="hint">正在检查文件…</div>
      <el-alert v-else-if="checkError" :title="checkError" type="error" :closable="false" show-icon />

      <!-- 第二步：预检结果（确认后才执行） -->
      <template v-else-if="check && !running && !result">
        <div class="summary">
          共 <b>{{ check.statementCount }}</b> 条语句，{{ formatSize(check.sizeBytes) }}。
          语句会在当前连接上<b>依次执行</b>，遇到第一条出错的语句即停止，已执行的语句<b>不会回滚</b>。
        </div>
        <el-alert
          v-if="blockedByReadOnly"
          type="warning"
          :closable="false"
          show-icon
          title="只读模式下不能执行这个文件"
          :description="`${check.readOnlyBlocked}。请关闭本窗口，把顶部的「模式」切到读写后再执行。`"
        />
        <div v-if="check.dangerCount > 0" class="dangers">
          <div class="dangers-title">
            文件里有 {{ check.dangerCount }} 条危险语句，执行前请确认：
          </div>
          <div v-for="(d, i) in check.dangers.slice(0, 5)" :key="i" class="danger-item">
            <div class="danger-head">
              <span class="danger-line">第 {{ d.line }} 行</span>
              <span class="danger-reason">{{ d.reason }}</span>
            </div>
            <pre class="sql-preview">{{ d.preview }}</pre>
          </div>
          <div v-if="check.dangerCount > 5" class="hint">另有 {{ check.dangerCount - 5 }} 条未列出</div>
        </div>
      </template>

      <!-- 第三步：执行中 -->
      <template v-else-if="running">
        <el-progress :percentage="percent" :stroke-width="10" />
        <div class="hint">
          已执行 {{ progress.done }} / {{ progress.total }} 条语句，影响 {{ progress.affected }} 行。
          大文件可能需要几分钟，执行期间请勿关闭该标签。
        </div>
      </template>

      <!-- 第四步：结果 -->
      <template v-else-if="result">
        <el-alert
          v-if="result.failure"
          type="error"
          :closable="false"
          show-icon
          :title="`第 ${result.failure.index + 1} 条语句（第 ${result.failure.line} 行）执行失败，已停止`"
          :description="result.failure.message"
        />
        <el-alert v-else-if="result.cancelled" type="warning" :closable="false" show-icon title="已停止执行" />
        <el-alert v-else type="success" :closable="false" show-icon title="执行完成" />
        <div class="summary">
          <template v-if="result.failure">
            在此之前已执行 {{ result.failure.index }} 条语句（影响 {{ result.affected }} 行），<b>不会回滚</b>。
            修好文件后可以重新执行；或先把已生效的改动处理掉。
            <pre class="sql-preview">{{ result.failure.preview }}</pre>
          </template>
          <template v-else-if="result.cancelled">
            已执行 {{ result.executed }} / {{ result.statementCount }} 条语句，影响 {{ result.affected }} 行，不会回滚。
          </template>
          <template v-else>
            {{ result.statementCount }} 条语句全部成功，影响 {{ result.affected }} 行，用时
            {{ formatDuration(result.elapsedMs) }}。
          </template>
        </div>
      </template>

      <el-alert v-if="runError" :title="runError" type="error" :closable="false" show-icon class="run-error" />
    </div>

    <template #footer>
      <template v-if="running">
        <el-button type="danger" plain :icon="'VideoPause'" :loading="stopping" @click="stop">
          停止
        </el-button>
      </template>
      <template v-else-if="result">
        <el-button @click="reset">再执行一个文件</el-button>
        <el-button type="primary" @click="emit('update:visible', false)">关闭</el-button>
      </template>
      <template v-else>
        <el-button @click="emit('update:visible', false)">取消</el-button>
        <el-button
          type="primary"
          :icon="'VideoPlay'"
          :disabled="!canRun"
          :loading="checking"
          @click="execute"
        >
          执行
        </el-button>
      </template>
    </template>
  </el-dialog>
</template>

<style scoped lang="scss">
.source-body {
  display: flex;
  flex-direction: column;
  gap: 12px;
}
.file-row {
  display: flex;
  gap: 8px;
  align-items: center;
}
.file-input {
  flex: 1;
  cursor: pointer;
}
.hint {
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.summary {
  font-size: 13px;
  line-height: 1.7;
  color: var(--el-text-color-regular);
}
.dangers {
  padding: 8px 10px;
  border-radius: var(--app-radius-xs);
  background: var(--el-color-danger-light-9);
  display: flex;
  flex-direction: column;
  gap: 8px;
}
.dangers-title {
  font-size: 13px;
  font-weight: 600;
  color: var(--el-color-danger);
}
.danger-head {
  display: flex;
  gap: 10px;
  font-size: 12px;
}
.danger-line {
  color: var(--el-color-danger);
  font-weight: 600;
  flex-shrink: 0;
}
.danger-reason {
  color: var(--el-text-color-regular);
}
.sql-preview {
  margin: 4px 0 0;
  padding: 6px 8px;
  max-height: 120px;
  overflow: auto;
  border-radius: var(--app-radius-xs);
  background: var(--el-fill-color-light);
  font-family: var(--app-font-mono);
  font-size: 12px;
  white-space: pre-wrap;
  word-break: break-all;
  color: var(--el-text-color-regular);
}
.run-error {
  margin-top: 4px;
}
</style>
