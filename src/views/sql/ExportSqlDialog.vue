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
import { dbCancelSqlFile, dbExportSqlFile, type DbExportSqlSummary } from "@/api/db";
import type { DbFileProgressEvent } from "@/api/types";
import { errorMessage } from "@/utils/error";
import { formatSize } from "@/utils/format";

/** 导出对象。 */
export interface ExportTarget {
  connId: string;
  /** 单表模式：表名（可带限定名）。与 tables / sql 三选一。 */
  table?: string;
  /** 多表 / 整库模式：候选表与视图列表（打开时默认全选）。与 table / sql 三选一。 */
  tables?: string[];
  /** 多表模式 MySQL 用：为不带前缀的表名自动拼上 `<qualifyDb>.<table>`。 */
  qualifyDb?: string | null;
  /** 表/多表所在库（仅用于展示与默认文件名）。 */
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
const isMultiTable = computed(() => !isQuery.value && (props.target?.tables?.length ?? 0) > 0);

/** 表模式导出哪些内容。 */
const content = ref<"both" | "schema" | "data">("both");
/** 表模式含结构时：建表前是否写入 DROP TABLE/VIEW IF EXISTS。 */
const dropTable = ref(true);
/** 单表模式含数据时：可选行过滤条件（WHERE 后的条件表达式）。 */
const filter = ref("");
/** 多表模式：已勾选的表名集合。 */
const selectedTables = ref<string[]>([]);
/** 多表模式：表名筛选关键字。 */
const tableKeyword = ref("");
/** 查询模式：INSERT 的目标表名。 */
const insertInto = ref("");
const path = ref("");
const exporting = ref(false);
/** 已点「停止」，等后端收尾。 */
const stopping = ref(false);
/** 已写出的行数（进度事件）。 */
const rowsDone = ref(0);

const allCandidateTables = computed(() => props.target?.tables ?? []);
const filteredTables = computed(() => {
  const kw = tableKeyword.value.trim().toLowerCase();
  if (!kw) return allCandidateTables.value;
  return allCandidateTables.value.filter((t) => t.toLowerCase().includes(kw));
});

function selectAllTables(): void {
  const set = new Set(selectedTables.value);
  for (const t of filteredTables.value) set.add(t);
  selectedTables.value = allCandidateTables.value.filter((t) => set.has(t));
}

function clearSelectedTables(): void {
  if (!tableKeyword.value.trim()) {
    selectedTables.value = [];
    return;
  }
  const remove = new Set(filteredTables.value);
  selectedTables.value = selectedTables.value.filter((t) => !remove.has(t));
}

const objectLabel = computed(() => {
  const t = props.target;
  if (!t) return "";
  if (t.sql) return "最近一次执行的查询结果";
  if (t.tables?.length) {
    const prefix = t.database ? `库 ${t.database} · ` : "";
    return `${prefix}已选 ${selectedTables.value.length} / ${t.tables.length} 张表`;
  }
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
      dropTable.value = true;
      filter.value = "";
      tableKeyword.value = "";
      selectedTables.value = [...(props.target?.tables ?? [])];
      insertInto.value = "";
      path.value = "";
      exporting.value = false;
      stopping.value = false;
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
  // 默认文件名：多表模式取库名，单表取表名（去掉 db. 前缀），查询模式用 query_result。
  const rawBase = isMultiTable.value
    ? props.target?.database || "database"
    : (props.target?.table ?? "query_result").split(".").pop() || "export";
  const base = rawBase.replace(/[\\/:*?"<>|]/g, "_") || "export";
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
  if (isMultiTable.value && selectedTables.value.length === 0) {
    ElMessage.warning("请至少选择一张要导出的表");
    return;
  }
  const targetTable = insertInto.value.trim();
  if (t.sql && !targetTable) {
    ElMessage.warning("请填写 INSERT 的目标表名");
    return;
  }
  if (!path.value) await pickPath();
  if (!path.value) return; // 用户取消了保存对话框
  exporting.value = true;
  rowsDone.value = 0;
  stopping.value = false;
  try {
    const filterExpr =
      !t.sql && !isMultiTable.value && content.value !== "schema" ? filter.value.trim() : "";
    const multiTables = isMultiTable.value
      ? selectedTables.value.map((name) =>
          t.qualifyDb && !name.includes(".") ? `${t.qualifyDb}.${name}` : name,
        )
      : null;
    const summary = await dbExportSqlFile(
      t.connId,
      {
        table: t.sql || isMultiTable.value ? null : (t.table ?? null),
        tables: multiTables,
        sql: t.sql ?? null,
        insertInto: t.sql ? targetTable : null,
        filter: filterExpr || null,
        withDdl: !t.sql && content.value !== "data",
        dropTable: dropTable.value,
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
    const msg = errorMessage(e);
    if (msg.includes("取消")) {
      ElMessage.info("已停止导出，不完整的文件已删除");
    } else {
      ElMessage.error("导出失败：" + msg);
    }
  } finally {
    exporting.value = false;
  }
}

/** 停止导出：后端删除不完整的文件并以「已取消」返回。 */
async function stop(): Promise<void> {
  const connId = props.target?.connId;
  if (!connId || stopping.value) return;
  stopping.value = true;
  try {
    await dbCancelSqlFile(connId);
  } catch (e) {
    ElMessage.error("停止失败：" + errorMessage(e));
    stopping.value = false;
  }
}
</script>

<template>
  <el-dialog
    :model-value="visible"
    :title="isMultiTable ? '整库 / 多表导出 SQL 文件' : '导出 SQL 文件'"
    :width="isMultiTable ? '580px' : '540px'"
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

      <el-form-item v-if="isMultiTable" label="选择表">
        <div class="table-picker">
          <div class="picker-bar">
            <el-input
              v-model="tableKeyword"
              size="small"
              clearable
              placeholder="按表名筛选…"
              :disabled="exporting"
              class="picker-search"
            />
            <el-button size="small" link :disabled="exporting" @click="selectAllTables">
              {{ tableKeyword.trim() ? "全选匹配" : "全选" }}
            </el-button>
            <el-button size="small" link :disabled="exporting" @click="clearSelectedTables">
              {{ tableKeyword.trim() ? "取消匹配" : "清空" }}
            </el-button>
          </div>
          <el-checkbox-group v-model="selectedTables" :disabled="exporting" class="picker-list">
            <el-checkbox
              v-for="name in filteredTables"
              :key="name"
              :value="name"
              class="picker-item"
            >
              <span class="mono" :title="name">{{ name }}</span>
            </el-checkbox>
            <div v-if="filteredTables.length === 0" class="picker-empty">无匹配表名</div>
          </el-checkbox-group>
        </div>
      </el-form-item>

      <el-form-item v-if="!isQuery" label="内容">
        <el-radio-group v-model="content" :disabled="exporting">
          <el-radio-button value="both">结构和数据</el-radio-button>
          <el-radio-button value="schema">仅结构</el-radio-button>
          <el-radio-button value="data">仅数据</el-radio-button>
        </el-radio-group>
      </el-form-item>

      <el-form-item v-if="!isQuery && content !== 'data'" label="建表选项">
        <el-checkbox v-model="dropTable" :disabled="exporting">
          建表前写入 <code>DROP TABLE IF EXISTS</code>
        </el-checkbox>
      </el-form-item>

      <el-form-item v-if="!isQuery && !isMultiTable && content !== 'schema'" label="过滤条件">
        <el-input
          v-model="filter"
          clearable
          placeholder="可选，如 status = 1 AND id > 100（带不带 WHERE 均可）"
          :disabled="exporting"
        />
      </el-form-item>

      <el-form-item v-if="isQuery" label="目标表名">
        <el-input
          v-model="insertInto"
          placeholder="结果行写成 INSERT INTO <表名>，如 query_result"
          maxlength="128"
          :disabled="exporting"
        />
      </el-form-item>

      <!-- 只挂输入框根元素的一个 click：再加 append 按钮会冒泡到根元素，一次点击弹两个保存对话框 -->
      <el-form-item label="保存位置">
        <el-input
          v-model="path"
          readonly
          placeholder="点击选择保存位置"
          class="path-input"
          @click="!exporting && pickPath()"
        >
          <template #suffix>
            <el-icon class="path-icon"><FolderOpened /></el-icon>
          </template>
        </el-input>
      </el-form-item>

      <el-form-item v-if="exporting" label=" ">
        <span class="progress-text">正在导出，已写出 {{ rowsDone.toLocaleString() }} 行…（大表可能需要几分钟）</span>
      </el-form-item>

      <div class="dialog-hint">
        同名文件会被覆盖。导出的是只读查询加写本地文件，只读模式下也可用；
        文件为 UTF-8 编码，方言与当前连接一致。
        <template v-if="isMultiTable">
          多表导出会自动把普通表排在视图前面（PostgreSQL 外键在所有表数据导完后统一添加）；仅数据模式会自动跳过视图。
        </template>
        <template v-if="!isQuery && content !== 'data' && dropTable">
          含建表语句时，文件开头会先写 <code>DROP TABLE IF EXISTS</code>（视图为 <code>DROP VIEW IF EXISTS</code>）。
        </template>
        <template v-else-if="!isQuery && content !== 'data'">
          不写 <code>DROP TABLE</code>：若目标库已有同名表，导入时会报错而不覆盖旧表。
        </template>
        <template v-else-if="isQuery">
          导出的是 INSERT 语句，目标表需要事先存在。
        </template>
      </div>
    </el-form>
    <template #footer>
      <el-button
        v-if="exporting"
        type="danger"
        plain
        :icon="'VideoPause'"
        :loading="stopping"
        @click="stop"
      >
        停止导出
      </el-button>
      <template v-else>
        <el-button @click="emit('update:visible', false)">取消</el-button>
        <el-button type="primary" @click="run">导出</el-button>
      </template>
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
.path-icon {
  color: var(--el-text-color-secondary);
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
.dialog-hint code,
:deep(.el-checkbox__label) code {
  font-family: var(--app-font-mono);
}

.table-picker {
  width: 100%;
  border: 1px solid var(--el-border-color-lighter);
  border-radius: var(--app-radius-sm);
  padding: 6px 8px;
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.picker-bar {
  display: flex;
  align-items: center;
  gap: 6px;
}
.picker-search {
  flex: 1;
}
.picker-list {
  display: grid;
  grid-template-columns: repeat(2, minmax(0, 1fr));
  gap: 2px 10px;
  max-height: 170px;
  overflow-y: auto;
  padding: 2px 2px;
}
.picker-item {
  margin-right: 0;
  height: 24px;
  overflow: hidden;
}
.picker-item :deep(.el-checkbox__label) {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 12px;
}
.picker-empty {
  grid-column: 1 / -1;
  text-align: center;
  font-size: 12px;
  color: var(--el-text-color-secondary);
  padding: 12px 0;
}
</style>
