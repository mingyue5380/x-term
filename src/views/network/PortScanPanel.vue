<!--
  PortScanPanel.vue — 端口扫描（网络页第二个 Tab）

  - 本机模式：从 X-Term 所在机器发起 TCP connect 扫描（不依赖服务器工具）
  - SSH 模式：在所选 SSH 会话的服务器上扫描（优先 nmap，回退 python3）
  进度/开放端口/最终结果通过 network:scan_* 事件实时推送。
-->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, ref } from "vue";
import { ElMessage } from "element-plus";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { useSessionsStore } from "@/stores/sessions";
import { errorMessage } from "@/utils/error";
import {
  networkScanCancel,
  networkScanStart,
  type ScanDoneEvent,
  type ScanMode,
  type ScanParams,
  type ScanProgressEvent,
  type ScanResult,
  type ScanResultEvent,
} from "@/api/network";

defineOptions({ name: "PortScanPanel" });

const COMMON_PORTS =
  "21,22,23,25,53,80,110,135,139,143,443,445,1433,1521,3306,3389,5432,5900,6379,8080,8443,9200,27017";

const sessions = useSessionsStore();
const sshSessions = computed(() =>
  sessions.sessions.filter((s) => !s.protocol || s.protocol === "ssh"),
);

// ---- 表单 ----------------------------------------------------------------
const mode = ref<ScanMode>("local");
const host = ref("");
const ports = ref(COMMON_PORTS);
const timeoutMs = ref(1000);
const concurrency = ref(100);
const sessionId = ref("");

// ---- 运行状态 ------------------------------------------------------------
const running = ref(false);
const scanId = ref("");
const cancelled = ref(false);
const error = ref("");
const progress = reactive({ completed: 0, total: 0, open: 0 });
const results = ref<ScanResult[]>([]);
const showOnlyInteresting = ref(true);
const page = ref(1);
const pageSize = 100;

const canStart = computed(
  () =>
    !running.value &&
    !!host.value.trim() &&
    !!ports.value.trim() &&
    (mode.value === "local" || !!sessionId.value),
);

const percent = computed(() => {
  if (!progress.total) return 0;
  return Math.max(0, Math.min(100, Math.floor((progress.completed / progress.total) * 100)));
});

const progressStatus = computed<"" | "success" | "exception" | "warning">(() => {
  if (running.value) return "";
  if (error.value) return "exception";
  if (cancelled.value) return "warning";
  return "success";
});

const sortedResults = computed(() =>
  [...results.value].sort((a, b) => a.port - b.port),
);

const filteredResults = computed(() =>
  showOnlyInteresting.value
    ? sortedResults.value.filter((r) => r.state === "open" || r.state === "error")
    : sortedResults.value,
);

const pagedResults = computed(() => {
  const start = (page.value - 1) * pageSize;
  return filteredResults.value.slice(start, start + pageSize);
});

const counts = computed(() => {
  const c = { open: 0, closed: 0, filtered: 0, error: 0 };
  for (const r of results.value) {
    if (r.state in c) c[r.state as keyof typeof c] += 1;
  }
  return c;
});

function stateLabel(state: string): string {
  switch (state) {
    case "open":
      return "开放";
    case "closed":
      return "关闭";
    case "filtered":
      return "过滤";
    case "error":
      return "错误";
    default:
      return state;
  }
}

function stateTagType(state: string): "" | "success" | "warning" | "info" | "danger" {
  switch (state) {
    case "open":
      return "success";
    case "closed":
      return "info";
    case "filtered":
      return "warning";
    case "error":
      return "danger";
    default:
      return "info";
  }
}

/** 同一端口以最新结果为准（扫描中先收到开放端口，done 会用全量结果覆盖）。 */
function upsertResult(result: ScanResult) {
  const idx = results.value.findIndex((r) => r.port === result.port);
  if (idx >= 0) results.value[idx] = result;
  else results.value.push(result);
}

function resetResults(kind: ScanMode) {
  results.value = [];
  page.value = 1;
  cancelled.value = false;
  error.value = "";
  progress.completed = 0;
  progress.total = 0;
  progress.open = 0;
  showOnlyInteresting.value = kind === "local" ? true : false;
}

async function start() {
  if (!canStart.value) {
    ElMessage.warning(
      mode.value === "ssh" ? "请选择 SSH 会话并填写目标主机/端口" : "请填写目标主机与端口",
    );
    return;
  }
  if (!/^[0-9,\-\s]+$/.test(ports.value)) {
    ElMessage.warning("端口格式不正确，示例：22,80,8000-8100");
    return;
  }
  resetResults(mode.value);
  running.value = true;
  scanId.value =
    typeof crypto !== "undefined" && "randomUUID" in crypto
      ? crypto.randomUUID()
      : "scan_" + Date.now().toString(36);

  const params: ScanParams = {
    mode: mode.value,
    host: host.value.trim(),
    ports: ports.value.trim(),
    timeoutMs: timeoutMs.value,
    concurrency: concurrency.value,
    sessionId: mode.value === "ssh" ? sessionId.value : null,
  };
  try {
    await networkScanStart(params, scanId.value);
  } catch (e) {
    running.value = false;
    error.value = errorMessage(e);
    ElMessage.error("启动扫描失败：" + error.value);
  }
}

async function cancel() {
  if (!scanId.value) return;
  try {
    await networkScanCancel(scanId.value);
    ElMessage.info("正在取消扫描...");
  } catch (e) {
    ElMessage.error("取消失败：" + errorMessage(e));
  }
}

// ---- 事件订阅 ------------------------------------------------------------
const unlistens: UnlistenFn[] = [];
let unmounted = false;

async function track(p: Promise<UnlistenFn>) {
  try {
    const fn = await p;
    if (unmounted) fn();
    else unlistens.push(fn);
  } catch (e) {
    console.error("订阅扫描事件失败:", e);
  }
}

onMounted(async () => {
  if (!sessions.loaded) {
    try {
      await sessions.load();
    } catch {
      /* ignore */
    }
  }
  if (!sessionId.value && sshSessions.value.length > 0) {
    sessionId.value = sshSessions.value[0].id;
  }

  await track(
    listen<ScanProgressEvent>("network:scan_progress", (e) => {
      if (e.payload.scanId !== scanId.value) return;
      progress.completed = e.payload.completed;
      progress.total = e.payload.total;
      progress.open = e.payload.open;
    }),
  );
  await track(
    listen<ScanResultEvent>("network:scan_result", (e) => {
      if (e.payload.scanId !== scanId.value) return;
      upsertResult(e.payload.result);
      progress.open = counts.value.open;
    }),
  );
  await track(
    listen<ScanDoneEvent>("network:scan_done", (e) => {
      if (e.payload.scanId !== scanId.value) return;
      running.value = false;
      cancelled.value = e.payload.cancelled;
      error.value = e.payload.error ?? "";
      results.value = e.payload.results;
      page.value = 1;
      progress.completed = e.payload.results.length;
      progress.total = Math.max(progress.total, e.payload.results.length);
      progress.open = counts.value.open;
      if (e.payload.error) {
        ElMessage.error("扫描失败：" + e.payload.error);
      } else if (e.payload.cancelled) {
        ElMessage.warning("扫描已取消（已保留部分结果）");
      } else {
        ElMessage.success(`扫描完成，开放 ${counts.value.open} 个端口`);
      }
    }),
  );
});

onBeforeUnmount(() => {
  unmounted = true;
  for (const fn of unlistens) fn();
  unlistens.length = 0;
  // 离开网络页（锁库/退出）时取消仍在运行的扫描。
  if (running.value && scanId.value) {
    void networkScanCancel(scanId.value).catch(() => {});
  }
});
</script>

<template>
  <div class="scan-panel">
    <div class="scan-form surface-card">
      <div class="form-grid">
        <div class="field">
          <label>扫描方式</label>
          <el-radio-group v-model="mode" :disabled="running">
            <el-radio-button value="local">本机扫描</el-radio-button>
            <el-radio-button value="ssh">经 SSH 会话</el-radio-button>
          </el-radio-group>
        </div>

        <div v-if="mode === 'ssh'" class="field">
          <label>SSH 会话</label>
          <el-select
            v-model="sessionId"
            filterable
            :disabled="running"
            placeholder="选择 SSH 会话"
            class="full-width"
          >
            <el-option
              v-for="s in sshSessions"
              :key="s.id"
              :label="`${s.name} (${s.host})`"
              :value="s.id"
            />
          </el-select>
        </div>

        <div class="field">
          <label>目标主机</label>
          <el-input
            v-model="host"
            :disabled="running"
            placeholder="IP 或域名，如 192.168.1.10"
            @keyup.enter="start"
          />
        </div>

        <div class="field wide">
          <label>端口</label>
          <div class="preset-row">
            <el-input
              v-model="ports"
              :disabled="running"
              placeholder="22,80,443,8000-8100"
            />
            <el-button link size="small" :disabled="running" @click="ports = COMMON_PORTS">
              常用端口
            </el-button>
            <el-button link size="small" :disabled="running" @click="ports = '1-1024'">
              1-1024
            </el-button>
            <el-button link size="small" :disabled="running" @click="ports = ''">清空</el-button>
          </div>
        </div>

        <div class="field">
          <label>单端口超时 (ms)</label>
          <el-input-number
            v-model="timeoutMs"
            :min="50"
            :max="10000"
            :step="100"
            :disabled="running"
          />
        </div>

        <div class="field">
          <label>并发数</label>
          <el-input-number v-model="concurrency" :min="1" :max="512" :disabled="running" />
        </div>
      </div>

      <div v-if="mode === 'ssh'" class="hint">
        SSH 扫描在服务器上执行：优先 nmap -sT，未安装时回退 python3；扫描的是服务器视角的网络。
      </div>
      <div class="form-actions">
        <span class="hint">本机扫描不需要服务器安装任何工具；端口上限 5000 个。</span>
        <div class="actions">
          <el-button v-if="running" @click="cancel">取消扫描</el-button>
          <el-button type="primary" :disabled="!canStart" :loading="running" @click="start">
            开始扫描
          </el-button>
        </div>
      </div>
    </div>

    <div v-if="running || results.length || error" class="scan-progress surface-card">
      <el-progress
        :percentage="percent"
        :status="progressStatus"
        :indeterminate="running && mode === 'ssh' && progress.completed === 0"
        :stroke-width="8"
      />
      <div class="chips">
        <el-tag size="small" effect="plain">
          已完成 {{ progress.completed }}/{{ progress.total || "-" }}
        </el-tag>
        <el-tag size="small" type="success" effect="light">开放 {{ counts.open }}</el-tag>
        <el-tag size="small" type="info" effect="light">关闭 {{ counts.closed }}</el-tag>
        <el-tag size="small" type="warning" effect="light">过滤 {{ counts.filtered }}</el-tag>
        <el-tag v-if="counts.error" size="small" type="danger" effect="light">
          错误 {{ counts.error }}
        </el-tag>
      </div>
    </div>

    <div class="scan-results surface-card">
      <div class="results-toolbar">
        <span class="results-title">扫描结果</span>
        <el-switch
          v-model="showOnlyInteresting"
          active-text="仅显示开放/错误"
          @change="page = 1"
        />
      </div>

      <el-alert
        v-if="error"
        :title="error"
        type="error"
        show-icon
        :closable="false"
        class="scan-error"
      />

      <div class="results-body">
        <el-empty
          v-if="filteredResults.length === 0"
          :description="results.length ? '没有符合筛选条件的结果' : '填写目标与端口后开始扫描'"
        />
        <el-table
          v-else
          :data="pagedResults"
          stripe
          height="100%"
          class="results-table"
          empty-text="暂无结果"
        >
          <el-table-column label="主机" prop="host" min-width="140" />
          <el-table-column label="端口" prop="port" width="90" sortable />
          <el-table-column label="状态" width="100">
            <template #default="{ row }">
              <el-tag :type="stateTagType(row.state)" size="small" effect="light">
                {{ stateLabel(row.state) }}
              </el-tag>
            </template>
          </el-table-column>
          <el-table-column label="延迟" width="100">
            <template #default="{ row }">
              {{ row.latencyMs == null ? "-" : `${row.latencyMs} ms` }}
            </template>
          </el-table-column>
          <el-table-column label="详情" prop="detail" min-width="200">
            <template #default="{ row }">{{ row.detail || "-" }}</template>
          </el-table-column>
        </el-table>
      </div>

      <div v-if="filteredResults.length > pageSize" class="results-pager">
        <el-pagination
          v-model:current-page="page"
          :page-size="pageSize"
          :total="filteredResults.length"
          layout="prev, pager, next, total"
          background
        />
      </div>
    </div>
  </div>
</template>

<style scoped lang="scss">
.scan-panel {
  display: flex;
  flex-direction: column;
  gap: 10px;
  height: 100%;
  min-height: 0;
  padding-bottom: 14px;
  box-sizing: border-box;
}

.scan-form {
  flex-shrink: 0;
  padding: 14px 16px 12px;
}

.form-grid {
  display: grid;
  grid-template-columns: 220px minmax(220px, 1fr) 150px 120px;
  gap: 10px 16px;
  align-items: end;
}

.field {
  display: flex;
  flex-direction: column;
  gap: 5px;
  min-width: 0;
}

.field > label {
  font-size: 12px;
  color: var(--el-text-color-secondary);
}

.field :deep(.el-input-number) {
  width: 100%;
}

.field.wide {
  grid-column: span 2;
}

.full-width {
  width: 100%;
}

/* 端口输入框与快捷按钮同一行：按钮在输入框右侧，垂直居中，行高与其它输入项一致。 */
.preset-row {
  display: flex;
  align-items: center;
  gap: 4px;
  min-width: 0;
}

.preset-row :deep(.el-input) {
  flex: 1;
  min-width: 0;
}

.hint {
  margin-top: 10px;
  font-size: 12px;
  color: var(--el-text-color-secondary);
  line-height: 1.5;
}

.form-actions {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  margin-top: 12px;
}

.form-actions .hint {
  margin-top: 0;
}

.actions {
  display: flex;
  gap: 8px;
  flex-shrink: 0;
}

.scan-progress {
  flex-shrink: 0;
  padding: 10px 16px;
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.chips {
  display: flex;
  gap: 6px;
  flex-wrap: wrap;
}

.scan-results {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
  padding: 10px 16px 12px;
}

.results-toolbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  flex-shrink: 0;
  margin-bottom: 8px;
}

.results-title {
  font-size: 13px;
  font-weight: 600;
  color: var(--el-text-color-primary);
}

.scan-error {
  flex-shrink: 0;
  margin-bottom: 8px;
}

.results-body {
  flex: 1;
  min-height: 0;
  overflow: hidden;
}

.results-table {
  height: 100%;
}

.results-pager {
  flex-shrink: 0;
  display: flex;
  justify-content: flex-end;
  padding-top: 8px;
}

@media (max-width: 1100px) {
  .form-grid {
    grid-template-columns: 1fr 1fr;
  }
  .field.wide {
    grid-column: span 2;
  }
}
</style>
