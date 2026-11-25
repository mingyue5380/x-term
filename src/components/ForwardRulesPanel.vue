<!--
  ForwardRulesPanel.vue — 端口转发（SSH 隧道）面板

  原 ForwardView 的主体，嵌入「网络」页的“端口转发”Tab：
  - 列出所有转发规则（forwardListRules）
  - 新建 / 编辑 / 删除规则
  - 启动 / 停止隧道（forwardStart / forwardStop）
  - 支持三类转发：Local（-L）、Remote（-R）、Dynamic SOCKS5（-D）

  运行状态以后端真实状态为准（forwardListRunning + forward:state 事件）。
-->
<script setup lang="ts">
import { computed, onMounted, onUnmounted, reactive, ref } from "vue";
import { ElMessage, ElMessageBox } from "element-plus";
import type { FormInstance, FormRules } from "element-plus";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { useSessionsStore } from "@/stores/sessions";
import { errorMessage } from "@/utils/error";
import {
  forwardDeleteRule,
  forwardListRules,
  forwardListRunning,
  forwardSaveRule,
  forwardStart,
  forwardStop,
} from "@/api/forward";
import type { ForwardRule } from "@/api/types";
import StatusDot from "@/components/StatusDot.vue";

const sessions = useSessionsStore();

/** 端口转发依赖 SSH；Telnet/RDP/VNC 会话不能作为隧道跳板。 */
const sshSessions = computed(() =>
  sessions.sessions.filter((s) => !s.protocol || s.protocol === "ssh"),
);

const rules = ref<ForwardRule[]>([]);
// 运行中的规则 id 集合：以后端真实状态为准（页面刷新/重新进入后同步，隧道
// 异常退出后由后端决定），不再依赖纯前端内存。
const running = ref<Set<string>>(new Set());
const loading = ref(false);
// 正在发起启动/停止请求的规则 id（用于按钮 loading）
const toggling = ref<Set<string>>(new Set());

// 类型中文标签映射
const kindLabel: Record<string, string> = {
  Local: "本地转发",
  Remote: "远程转发",
  Dynamic: "动态 SOCKS5",
};
const kindTagType: Record<string, "" | "success" | "warning" | "info" | "danger"> = {
  Local: "success",
  Remote: "warning",
  Dynamic: "info",
};

// ---- 弹窗表单 -------------------------------------------------------------
const dialogVisible = ref(false);
const dialogMode = ref<"create" | "edit">("create");
const formRef = ref<FormInstance>();

interface FormState {
  id: string | null;
  name: string;
  sessionId: string;
  kind: string;
  localHost: string;
  localPort: number;
  remoteHost: string;
  remotePort: number;
  autoStart: boolean;
  createdAt: string;
}

function emptyForm(): FormState {
  return {
    id: null,
    name: "",
    sessionId: "",
    kind: "Local",
    localHost: "127.0.0.1",
    localPort: 8080,
    remoteHost: "127.0.0.1",
    remotePort: 80,
    autoStart: false,
    createdAt: "",
  };
}

const form = reactive<FormState>(emptyForm());

const formRules: FormRules = {
  name: [{ required: true, message: "请输入规则名称", trigger: "blur" }],
  sessionId: [{ required: true, message: "请选择会话", trigger: "change" }],
  kind: [{ required: true, message: "请选择类型", trigger: "change" }],
  localHost: [{ required: true, message: "请输入本地绑定地址", trigger: "blur" }],
  localPort: [
    { required: true, message: "请输入本地端口", trigger: "blur" },
    { type: "number", min: 1, max: 65535, message: "端口范围 1-65535", trigger: "blur" },
  ],
  remoteHost: [{ required: true, message: "请输入远程地址", trigger: "blur" }],
  remotePort: [
    { required: true, message: "请输入远程端口", trigger: "blur" },
    { type: "number", min: 1, max: 65535, message: "端口范围 1-65535", trigger: "blur" },
  ],
};

// ---- 数据加载 -------------------------------------------------------------
async function loadRules() {
  loading.value = true;
  try {
    const [list, runningIds] = await Promise.all([
      forwardListRules(),
      forwardListRunning().catch(() => [] as string[]),
    ]);
    rules.value = list;
    running.value = new Set(runningIds);
  } catch (e) {
    ElMessage.error("加载转发规则失败：" + errorMessage(e));
  } finally {
    loading.value = false;
  }
}

function sessionName(id: string): string {
  const s = sessions.sessions.find((x) => x.id === id);
  return s ? s.name : "(未知会话)";
}

function isRunning(id: string): boolean {
  return running.value.has(id);
}

// ---- 新建 / 编辑 ----------------------------------------------------------
function openCreate() {
  dialogMode.value = "create";
  Object.assign(form, emptyForm());
  // 默认选第一个 SSH 会话
  if (sshSessions.value.length > 0) {
    form.sessionId = sshSessions.value[0].id;
  }
  dialogVisible.value = true;
}

function openEdit(row: ForwardRule) {
  dialogMode.value = "edit";
  Object.assign(form, {
    id: row.id,
    name: row.name,
    sessionId: row.sessionId,
    kind: row.kind,
    localHost: row.localHost,
    localPort: row.localPort,
    remoteHost: row.remoteHost,
    remotePort: row.remotePort,
    autoStart: row.autoStart,
    createdAt: row.createdAt,
  });
  dialogVisible.value = true;
}

async function submitForm() {
  if (!formRef.value) return;
  try {
    await formRef.value.validate();
  } catch {
    return;
  }
  const rule: ForwardRule = {
    id: form.id ?? cryptoId(),
    name: form.name.trim(),
    sessionId: form.sessionId,
    kind: form.kind,
    localHost: form.localHost.trim(),
    localPort: Number(form.localPort),
    remoteHost: form.remoteHost.trim(),
    remotePort: Number(form.remotePort),
    autoStart: !!form.autoStart,
    createdAt: form.createdAt || new Date().toISOString(),
  };
  try {
    // 用后端返回的最终规则（id 以后端落库为准），autoStart 才能命中真实 id。
    const saved = await forwardSaveRule(rule);
    const savedId = saved.id || rule.id;
    const wasRunning = running.value.has(savedId);
    dialogVisible.value = false;
    await loadRules();
    // autoStart 消费：保存后自动启动本规则（编辑运行中的规则时已在运行则跳过）。
    if (rule.autoStart && !wasRunning && !running.value.has(savedId)) {
      try {
        await forwardStart(savedId);
        running.value.add(savedId);
        ElMessage.success(`已保存并启动：${rule.name}`);
      } catch (e) {
        ElMessage.warning("规则已保存，但自动启动失败：" + errorMessage(e));
      }
    } else {
      ElMessage.success(dialogMode.value === "create" ? "已新建转发规则" : "已保存修改");
    }
  } catch (e) {
    ElMessage.error("保存失败：" + errorMessage(e));
  }
}

// 简单的本地 id 生成（后端若用 UUID 会被覆盖）
function cryptoId(): string {
  if (typeof crypto !== "undefined" && "randomUUID" in crypto) {
    return crypto.randomUUID();
  }
  return "fwd_" + Date.now().toString(36) + Math.random().toString(36).slice(2, 8);
}

// ---- 删除 -----------------------------------------------------------------
async function removeRule(row: ForwardRule) {
  try {
    await ElMessageBox.confirm(`确定删除转发规则「${row.name}」吗？`, "删除确认", {
      type: "warning",
      confirmButtonText: "删除",
      cancelButtonText: "取消",
    });
  } catch {
    return;
  }
  try {
    await forwardDeleteRule(row.id);
    running.value.delete(row.id);
    ElMessage.success("已删除");
    await loadRules();
  } catch (e) {
    ElMessage.error("删除失败：" + errorMessage(e));
  }
}

// ---- 启动 / 停止 ----------------------------------------------------------
async function startRule(row: ForwardRule) {
  toggling.value.add(row.id);
  try {
    await forwardStart(row.id);
    running.value.add(row.id);
    ElMessage.success(`已启动：${row.name}`);
  } catch (e) {
    ElMessage.error("启动失败：" + errorMessage(e));
  } finally {
    toggling.value.delete(row.id);
  }
}

async function stopRule(row: ForwardRule) {
  toggling.value.add(row.id);
  try {
    await forwardStop(row.id);
    running.value.delete(row.id);
    ElMessage.success(`已停止：${row.name}`);
  } catch (e) {
    ElMessage.error("停止失败：" + errorMessage(e));
  } finally {
    toggling.value.delete(row.id);
  }
}

onMounted(async () => {
  // 确保 sessions 已加载（用于显示会话名）
  if (!sessions.loaded) {
    try {
      await sessions.load();
    } catch {
      /* ignore */
    }
  }
  await loadRules();
});

// 订阅后端状态推送：隧道启动/停止/异常退出（SSH 断开）时实时更新标签。
// await listen 期间组件可能已卸载，resolve 出的 unlistenFn 必须立刻注销。
const forwardStateUnlisten = ref<UnlistenFn | null>(null);
let unmounted = false;
onMounted(async () => {
  try {
    const unlisten = await listen<{ ruleId: string; running: boolean; reason: string }>(
      "forward:state",
      (e) => {
        const { ruleId, running: isRunningNow, reason } = e.payload;
        if (isRunningNow) running.value.add(ruleId);
        else {
          running.value.delete(ruleId);
          // 非用户主动操作导致的状态变化（如 SSH 断开）给出提示。
          if (reason && reason !== "stopped" && reason !== "规则已删除") {
            const rule = rules.value.find((r) => r.id === ruleId);
            ElMessage.warning(`转发「${rule?.name ?? ruleId}」已停止：${reason}`);
          }
        }
      },
    );
    if (unmounted) unlisten();
    else forwardStateUnlisten.value = unlisten;
  } catch (e) {
    console.error("订阅 forward:state 失败:", e);
  }
});
onUnmounted(() => {
  unmounted = true;
  forwardStateUnlisten.value?.();
});
</script>

<template>
  <div class="forward-panel">
    <div class="panel-toolbar">
      <span class="toolbar-hint">通过 SSH 隧道转发本地 / 远程端口</span>
      <el-button type="primary" @click="openCreate">新建转发规则</el-button>
    </div>

    <div class="forward-body">
      <div class="rules-surface surface-card">
        <el-table
          v-loading="loading"
          :data="rules"
          empty-text="暂无转发规则，点击右上角“新建转发规则”创建"
          stripe
          height="100%"
          class="rules-table"
        >
          <el-table-column label="名称" prop="name" min-width="140">
            <template #default="{ row }">
              <span class="rule-name">{{ row.name }}</span>
            </template>
          </el-table-column>

          <el-table-column label="会话" min-width="140">
            <template #default="{ row }">{{ sessionName(row.sessionId) }}</template>
          </el-table-column>

          <el-table-column label="类型" width="120">
            <template #default="{ row }">
              <el-tag :type="kindTagType[row.kind] ?? 'info'" size="small" effect="light">
                {{ kindLabel[row.kind] ?? row.kind }}
              </el-tag>
            </template>
          </el-table-column>

          <el-table-column label="转发" min-width="220">
            <template #default="{ row }">
              <span class="addr">{{ row.localHost }}:{{ row.localPort }}</span>
              <span class="arrow">→</span>
              <span class="addr">{{ row.remoteHost }}:{{ row.remotePort }}</span>
            </template>
          </el-table-column>

          <el-table-column label="状态" width="110" align="center">
            <template #default="{ row }">
              <span class="forward-status">
                <StatusDot :tone="isRunning(row.id) ? 'success' : 'info'" :size="6" />
                {{ isRunning(row.id) ? "运行中" : "已停止" }}
              </span>
            </template>
          </el-table-column>

          <el-table-column label="操作" width="240" align="center" fixed="right">
            <template #default="{ row }">
              <el-button
                v-if="!isRunning(row.id)"
                type="primary"
                size="small"
                :loading="toggling.has(row.id)"
                @click="startRule(row)"
              >
                启动
              </el-button>
              <el-button
                v-else
                size="small"
                :loading="toggling.has(row.id)"
                @click="stopRule(row)"
              >
                停止
              </el-button>
              <el-button size="small" :disabled="isRunning(row.id)" @click="openEdit(row)">
                编辑
              </el-button>
              <el-button
                type="danger"
                size="small"
                link
                :disabled="isRunning(row.id)"
                @click="removeRule(row)"
              >
                删除
              </el-button>
            </template>
          </el-table-column>
        </el-table>
      </div>
    </div>

    <!-- 新建 / 编辑 弹窗 -->
    <el-dialog
      v-model="dialogVisible"
      :title="dialogMode === 'create' ? '新建转发规则' : '编辑转发规则'"
      width="560px"
      :close-on-click-modal="false"
      append-to-body
    >
      <el-form
        ref="formRef"
        :model="form"
        :rules="formRules"
        label-width="100px"
        label-position="right"
      >
        <el-form-item label="名称" prop="name">
          <el-input v-model="form.name" placeholder="例如：内网 web" />
        </el-form-item>

        <el-form-item label="会话" prop="sessionId">
          <el-select v-model="form.sessionId" placeholder="选择 SSH 会话" filterable style="width: 100%">
            <el-option
              v-for="s in sshSessions"
              :key="s.id"
              :label="s.name"
              :value="s.id"
            />
          </el-select>
        </el-form-item>

        <el-form-item label="类型" prop="kind">
          <el-select v-model="form.kind" style="width: 100%">
            <el-option label="本地转发 (Local)" value="Local" />
            <el-option label="远程转发 (Remote)" value="Remote" />
            <el-option label="动态 SOCKS5 (Dynamic)" value="Dynamic" />
          </el-select>
        </el-form-item>

        <el-form-item :label="form.kind === 'Remote' ? '本地目标' : '本地绑定'">
          <div class="port-row">
            <el-input v-model="form.localHost" placeholder="127.0.0.1" />
            <el-input-number v-model="form.localPort" :min="1" :max="65535" controls-position="right" />
          </div>
          <div v-if="form.kind === 'Remote'" class="form-hint">
            远端入站连接将被转发到的本地地址
          </div>
        </el-form-item>

        <el-form-item v-if="form.kind !== 'Dynamic'" label="远程目标">
          <div class="port-row">
            <el-input v-model="form.remoteHost" placeholder="127.0.0.1" />
            <el-input-number v-model="form.remotePort" :min="1" :max="65535" controls-position="right" />
          </div>
          <div v-if="form.kind === 'Remote'" class="form-hint">
            SSH 服务端监听的远端地址（通常填 0.0.0.0 或 localhost）
          </div>
        </el-form-item>

        <el-form-item label="自动启动">
          <el-switch v-model="form.autoStart" />
          <span class="form-hint">保存后自动启动本规则（启动失败不影响保存）</span>
        </el-form-item>
      </el-form>

      <template #footer>
        <el-button @click="dialogVisible = false">取消</el-button>
        <el-button type="primary" @click="submitForm">确定</el-button>
      </template>
    </el-dialog>
  </div>
</template>

<style scoped lang="scss">
.forward-panel {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
  box-sizing: border-box;
}

.panel-toolbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 10px 20px 0;
  flex-shrink: 0;
}

.toolbar-hint {
  font-size: 12px;
  color: var(--el-text-color-secondary);
}

.forward-body {
  flex: 1;
  min-height: 0;
  display: flex;
  padding: 10px 20px 16px;
}

.rules-surface {
  flex: 1;
  min-width: 0;
  min-height: 0;
  height: 100%;
  overflow: hidden;
}

.rules-table {
  flex: 1;
  min-height: 0;
}

.rule-name {
  font-weight: 500;
  color: var(--el-text-color-primary);
}

/* 状态用圆点 + 文本，避免浅色语义标签文字对比度偏低 */
.forward-status {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  font-size: 12px;
  color: var(--el-text-color-regular);
}

.addr {
  font-family: var(--app-font-mono);
  font-size: 13px;
  color: var(--el-text-color-regular);
}

.arrow {
  margin: 0 8px;
  color: var(--el-text-color-secondary);
}

.port-row {
  display: flex;
  gap: 8px;
  width: 100%;
}

.port-row .el-input {
  flex: 1;
}

.form-hint {
  margin-left: 12px;
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
</style>
