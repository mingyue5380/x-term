<!--
  ExportSqlDialog.vue — 把一张表 / 最近一次查询的结果导出为本地 SQL 文件。

  入口（SqlConsoleView）：
  - 左侧树表节点悬浮菜单的「导出 SQL 文件…」：整表导出，内容可选
    「结构和数据 / 仅结构 / 仅数据」。
  - 代码模式结果区的「导出 SQL 文件」：把最近一次执行的查询结果导出成 INSERT，
    需要填写 INSERT 的目标表名。

  只读操作（查询 + 写本地文件），只读模式下同样可用。写出的文件可在另一个库上用
  「执行 SQL 文件」或 DB MCP 的 source_sql 导入。后端引擎与 DB MCP 的 export_sql
  共用（commands::db::db_export_sql_file → database::sqlfile）。
-->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { ElMessage } from "element-plus";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { save } from "@tauri-apps/plugin-dialog";
import { formatDuration } from "@/api/audit";
import { dbExportSqlFile, type DbExportSqlSummary } from "@/api/db";
import type { DbFileProgressEvent } from "@/api/types";
import { errorMessage } from "@/utils/error";
import { formatSize } from "@/utils/format";

/** 导出对象。 */
export interface ExportTarget {
  connId: string;
  /** 表模式：表名（可带限定名）。与 sql 二选一。 */
  table?: string;
  /** 表所在库（仅用于展示）。 */
  database?: string | null;
  /** 查询模式：最近一次执行的只读查询。 */
  sql?: string;
}

const props = defineProps<{
  visible: boolean;
  target: ExportTarget | null;
}>();

const emit = defineEmits<{
  (e: "update:visible", v: boolean): void;
  (e: "exported", summary: DbExportSqlSummary, path: string): void;
}>();

const isQuery = computed(() => !!props.target?.sql);

/** 表模式导出哪些内容。 */
const content = ref<"both" | "schema" | "data">("both");
/** 查询模式：INSERT 的目标表名。 */
const insertInto = ref("");
const path = ref("");
const exporting = ref(false);
/** 已写出的行数（进度事件）。 */
const rowsDone = ref(0);

const objectLabel = computed(() => {
  const t = props.target;
  if (!t) return "";
  if (t.sql) return "最近一次执行的查询结果";
  // 已带限定名的表（MySQL `db.table`、PG `schema.table`）原样显示。
  if (t.table?.includes(".")) return t.table;
  return t.database ? `${t.database}.${t.table}` : (t.table ?? "");
});

/** 每次打开都从初始状态开始（不沿用上次的选项）。 */
watch(
  () => props.visible,
  (v) => {
    if (v) {
      content.value = "both";
      insertInto.value = "";
      path.value = "";
      exporting.value = false;
      rowsDone.value = 0;
    }
  },
);

// 进度：只认本连接上的导出事件。
let unlisten: UnlistenFn | null = null;
onMounted(async () => {
  try {
    unlisten = await listen<DbFileProgressEvent>("db:file_progress", (e) => {
      if (e.payload.op !== "export") return;
      if (props.target && e.payload.connId === props.target.connId) {
        rowsDone.value = e.payload.done;
      }
    });
  } catch {
    /* 监听失败只影响进度行数的显示 */
  }
});
onBeforeUnmount(() => {
  unlisten?.();
  unlisten = null;
});

async function pickPath(): Promise<void> {
  // 默认文件名取表名（去掉 db. 前缀）。
  const base = (props.target?.table ?? "query_result").split(".").pop() || "export";
  const picked = await save({
    title: "导出 SQL 文件",
    defaultPath: `${base}.sql`,
    filters: [{ name: "SQL 文件", extensions: ["sql"] }],
  });
  if (typeof picked === "string" && picked) path.value = picked;
}

async function run(): Promise<void> {
  const t = props.target;
  if (!t || exporting.value) return;
  if (!path.value) await pickPath();
  if (!path.value) return; // 用户取消了保存对话框
  const targetTable = insertInto.value.trim();
  if (t.sql && !targetTable) {
    ElMessage.warning("请填写 INSERT 的目标表名");
    return;
  }
  exporting.value = true;
  rowsDone.value = 0;
  try {
    const summary = await dbExportSqlFile(
      t.connId,
      {
        table: t.sql ? null : (t.table ?? null),
        sql: t.sql ?? null,
        insertInto: t.sql ? targetTable : null,
        // 含建表语句时文件里会先写 DROP TABLE IF EXISTS。
        withDdl: !t.sql && content.value !== "data",
        withData: !!t.sql || content.value !== "schema",
      },
      path.value,
    );
    ElMessage.success(
      `已导出${summary.object}：${summary.rows} 行，${formatSize(summary.bytes)}，用时 ${formatDuration(summary.elapsedMs)}`,
    );
    emit("exported", summary, path.value);
    emit("update:visible", false);
  } catch (e) {
    ElMessage.error("导出失败：" + errorMessage(e));
  } finally {
    exporting.value = false;
  }
}
</script>

<template>
  <el-dialog
    :model-value="visible"
    title="导出 SQL 文件"
    width="540px"
    :close-on-click-modal="false"
    :close-on-press-escape="!exporting"
    :show-close="!exporting"
    append-to-body
    @update:model-value="emit('update:visible', $event)"
  >
    <el-form label-width="88px" label-position="right" @submit.prevent>
      <el-form-item label="导出对象">
        <span class="mono">{{ objectLabel }}</span>
      </el-form-item>

      <el-form-item v-if="!isQuery" label="内容">
        <el-radio-group v-model="content">
          <el-radio-button value="both">结构和数据</el-radio-button>
          <el-radio-button value="schema">仅结构</el-radio-button>
          <el-radio-button value="data">仅数据</el-radio-button>
        </el-radio-group>
      </el-form-item>

      <el-form-item v-else label="目标表名">
        <el-input
          v-model="insertInto"
          placeholder="结果行写成 INSERT INTO <表名>，如 query_result"
          maxlength="128"
        />
      </el-form-item>

      <el-form-item label="保存位置">
        <el-input
          v-model="path"
          readonly
          placeholder="点击选择保存位置"
          class="path-input"
          @click="!exporting && pickPath()"
        >
          <template #append>
            <el-button :icon="'FolderOpened'" :disabled="exporting" @click="pickPath" />
          </template>
        </el-input>
      </el-form-item>

      <el-form-item v-if="exporting" label=" ">
        <span class="progress-text">正在导出，已写出 {{ rowsDone.toLocaleString() }} 行…（大表可能需要几分钟）</span>
      </el-form-item>

      <div class="dialog-hint">
        同名文件会被覆盖。导出的是只读查询加写本地文件，只读模式下也可用；
        文件为 UTF-8 编码，方言与当前连接一致。
        <template v-if="!isQuery && content !== 'data'">含建表语句时，文件开头会先写 <code>DROP TABLE IF EXISTS</code>。</template>
        <template v-else-if="isQuery">
          导出的是 INSERT 语句，目标表需要事先存在。
        </template>
      </div>
    </el-form>
    <template #footer>
      <el-button :disabled="exporting" @click="emit('update:visible', false)">取消</el-button>
      <el-button type="primary" :loading="exporting" @click="run">导出</el-button>
    </template>
  </el-dialog>
</template>

<style scoped lang="scss">
.mono {
  font-family: var(--app-font-mono);
  word-break: break-all;
}
.path-input {
  cursor: pointer;
}
.progress-text {
  font-size: 12px;
  color: var(--el-color-primary);
}
.dialog-hint {
  font-size: 12px;
  line-height: 1.7;
  color: var(--el-text-color-secondary);
}
.dialog-hint code {
  font-family: var(--app-font-mono);
}
</style>
