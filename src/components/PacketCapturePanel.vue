<!--
  PacketCapturePanel.vue — 远程抓包（网络页第三个 Tab）

  选 SSH 会话 → 远程运行 tcpdump -w -，stdout 的 pcap 二进制直接落盘，
  同时增量解析成报文摘要实时显示；stderr 作为 tcpdump 日志。
  sudo 密码只用于本次抓包，不落盘，启动后立即清空输入框。
-->
<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref } from "vue";
import { ElMessage } from "element-plus";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { save as saveFileDialog } from "@tauri-apps/plugin-dialog";
import { homeDir, join } from "@tauri-apps/api/path";
import { useSessionsStore } from "@/stores/sessions";
import { revealInFolder } from "@/api/system";
import { errorMessage } from "@/utils/error";
import { formatSize } from "@/utils/format";
import {
  networkCaptureStart,
  networkCaptureStop,
  type CaptureLogEvent,
  type CapturePacketsEvent,
  type CaptureParams,
  type CaptureState,
  type CaptureStateEvent,
} from "@/api/network";

defineOptions({ name: "PacketCapturePanel" });

const MAX_PACKET_LINES = 3000;
const MAX_LOG_LINES = 200;

const sessions = useSessionsStore();
const sshSessions = computed(() =>
  sessions.sessions.filter((s) => !s.protocol || s.protocol === "ssh"),
);

type Status = "idle" | "starting" | "running" | "stopped" | "done" | "error";

// ---- 表单 ----------------------------------------------------------------
const sessionId = ref("");
const iface = ref("any");
const filter = ref("");
const maxPackets = ref(0);
const useSudo = ref(false);
const sudoPassword = ref("");
const savePath = ref("");

// ---- 运行状态 ------------------------------------------------------------
const status = ref<Status>("idle");
const captureId = ref("");
const message = ref("");
const totalPackets = ref(0);
const totalBytes = ref(0);
const statePath = ref("");
const startedAt = ref(0);
const elapsedSecs = ref(0);
const packetLines = ref<string[]>([]);
const stderrLines = ref<string[]>([]);
const stickToBottom = ref(true);
const packetLogRef = ref<HTMLElement | null>(null);
let elapsedTimer: number | null = null;

const isRunning = computed(() => status.value === "starting" || status.value === "running");
const canStart = computed(() => !isRunning.value && !!sessionId.value);
const displayPath = computed(() => statePath.value || savePath.value);

const statusText = computed(() => {
  switch (status.value) {
    case "starting":
      return "启动中";
    case "running":
      return "抓包中";
    case "stopped":
      return "已停止";
    case "done":
      return "已完成";
    case "error":
      return "失败";
    default:
      return "未开始";
  }
});

const statusTagType = computed<"success" | "warning" | "info" | "danger">(() => {
  switch (status.value) {
    case "running":
      return "success";
    case "starting":
      return "warning";
    case "error":
      return "danger";
    case "done":
      return "success";
    default:
      return "info";
  }
});

const elapsedText = computed(() => {
  const s = Math.max(0, elapsedSecs.value);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = s % 60;
  return h > 0
    ? `${h}:${String(m).padStart(2, "0")}:${String(sec).padStart(2, "0")}`
    : `${m}:${String(sec).padStart(2, "0")}`;
});

function startTimer() {
  stopTimer();
  startedAt.value = Date.now();
  elapsedSecs.value = 0;
  elapsedTimer = window.setInterval(() => {
    elapsedSecs.value = Math.floor((Date.now() - startedAt.value) / 1000);
  }, 1000);
}

function stopTimer() {
  if (elapsedTimer !== null) {
    window.clearInterval(elapsedTimer);
    elapsedTimer = null;
  }
}

/** 默认文件名：x-term-capture-YYYYMMDD-HHMMSS.pcap */
async function defaultCapturePath(): Promise<string> {
  const pad = (n: number) => String(n).padStart(2, "0");
  const now = new Date();
  const stamp = `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(
    now.getHours(),
  )}${pad(now.getMinutes())}${pad(now.getSeconds())}`;
  return join(await homeDir(), `x-term-capture-${stamp}.pcap`);
}

async function chooseSavePath(): Promise<string | null> {
  try {
    const picked = await saveFileDialog({
      title: "选择 pcap 保存位置",
      defaultPath: savePath.value || (await defaultCapturePath()),
      filters: [{ name: "pcap", extensions: ["pcap"] }],
    });
    if (!picked) return null;
    savePath.value = picked;
    statePath.value = picked;
    return picked;
  } catch (e) {
    ElMessage.error("选择保存位置失败：" + errorMessage(e));
    return null;
  }
}

async function doChoosePath() {
  if (isRunning.value) return;
  await chooseSavePath();
}

async function start() {
  if (!sessionId.value) {
    ElMessage.warning("请选择 SSH 会话");
    return;
  }
  let path = savePath.value;
  if (!path) {
    const picked = await chooseSavePath();
    if (!picked) return;
    path = picked;
  }

  // 重置显示状态
  packetLines.value = [];
  stderrLines.value = [];
  totalPackets.value = 0;
  totalBytes.value = 0;
  message.value = "";
  statePath.value = path;
  stickToBottom.value = true;
  status.value = "starting";
  captureId.value =
    typeof crypto !== "undefined" && "randomUUID" in crypto
      ? crypto.randomUUID()
      : "cap_" + Date.now().toString(36);
  startTimer();

  const params: CaptureParams = {
    sessionId: sessionId.value,
    interface: iface.value.trim(),
    filter: filter.value.trim(),
    maxPackets: Math.max(0, Number(maxPackets.value) || 0),
    useSudo: useSudo.value,
    sudoPassword: useSudo.value && sudoPassword.value ? sudoPassword.value : null,
    localPath: path,
  };
  try {
    await networkCaptureStart(params, captureId.value);
  } catch (e) {
    status.value = "error";
    message.value = errorMessage(e);
    stopTimer();
    ElMessage.error("启动抓包失败：" + message.value);
  } finally {
    // 密码只用于本次启动，无论成功失败都立即清空。
    sudoPassword.value = "";
  }
}

async function stop() {
  if (!captureId.value) return;
  try {
    message.value = "正在停止并写入 pcap...";
    await networkCaptureStop(captureId.value);
  } catch (e) {
    ElMessage.error("停止失败：" + errorMessage(e));
  }
}

async function appendPackets(lines: string[]) {
  if (lines.length === 0) return;
  const merged = packetLines.value.concat(lines);
  packetLines.value =
    merged.length > MAX_PACKET_LINES ? merged.slice(merged.length - MAX_PACKET_LINES) : merged;
  await nextTick();
  const el = packetLogRef.value;
  if (el && stickToBottom.value) el.scrollTop = el.scrollHeight;
}

function onLogScroll() {
  const el = packetLogRef.value;
  if (!el) return;
  stickToBottom.value = el.scrollHeight - el.scrollTop - el.clientHeight < 40;
}

function clearDisplay() {
  packetLines.value = [];
  stderrLines.value = [];
  totalPackets.value = 0;
  totalBytes.value = 0;
}

function openFolder() {
  if (!displayPath.value) return;
  void revealInFolder(displayPath.value).catch((e) => ElMessage.warning(String(e)));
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
    console.error("订阅抓包事件失败:", e);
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
    listen<CapturePacketsEvent>("network:capture_packets", (e) => {
      if (e.payload.captureId !== captureId.value) return;
      totalPackets.value = e.payload.totalPackets;
      totalBytes.value = e.payload.bytes;
      void appendPackets(e.payload.packets);
    }),
  );
  await track(
    listen<CaptureStateEvent>("network:capture_state", (e) => {
      if (e.payload.captureId !== captureId.value) return;
      const p = e.payload;
      status.value = p.state as Status;
      totalPackets.value = p.packets;
      totalBytes.value = p.bytes;
      statePath.value = p.path || statePath.value;
      message.value = p.message ?? "";
      if (p.state === "running") {
        if (!startedAt.value) startTimer();
      } else {
        stopTimer();
        if (p.state === "error") {
          ElMessage.error("抓包失败：" + (p.message || "未知错误"));
        } else if (p.state === "stopped") {
          ElMessage.info("抓包已停止，pcap 已保存");
        } else if (p.state === "done") {
          ElMessage.success(`抓包完成：${p.packets} 个报文`);
        }
      }
    }),
  );
  await track(
    listen<CaptureLogEvent>("network:capture_log", (e) => {
      if (e.payload.captureId !== captureId.value) return;
      const merged = stderrLines.value.concat(e.payload.line);
      stderrLines.value =
        merged.length > MAX_LOG_LINES ? merged.slice(merged.length - MAX_LOG_LINES) : merged;
    }),
  );
});

onBeforeUnmount(() => {
  unmounted = true;
  for (const fn of unlistens) fn();
  unlistens.length = 0;
  stopTimer();
  // KeepAlive 下切 Tab/切页面不会卸载；只有锁库/退出时组件卸载，停止远端抓包。
  if (isRunning.value && captureId.value) {
    void networkCaptureStop(captureId.value).catch(() => {});
  }
});
</script>

<template>
  <div class="capture-panel">
    <div class="capture-form surface-card">
      <div class="form-grid">
        <div class="field">
          <label>SSH 会话</label>
          <el-select
            v-model="sessionId"
            filterable
            :disabled="isRunning"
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
          <label>网卡</label>
          <el-input v-model="iface" :disabled="isRunning" placeholder="any / eth0 / en0" />
        </div>

        <div class="field">
          <label>最大包数</label>
          <el-input-number
            v-model="maxPackets"
            :min="0"
            :max="1000000"
            :disabled="isRunning"
          />
          <span class="field-hint">0 = 不限</span>
        </div>

        <div class="field wide">
          <label>BPF 过滤（可选）</label>
          <el-input
            v-model="filter"
            :disabled="isRunning"
            placeholder="如 tcp port 80 or udp port 53"
          />
        </div>

        <div class="field wide">
          <label>保存到</label>
          <div class="path-row">
            <el-input v-model="savePath" readonly placeholder="选择 pcap 保存路径" />
            <el-button :disabled="isRunning" @click="doChoosePath">选择</el-button>
          </div>
        </div>

        <div class="field">
          <label>权限</label>
          <el-switch
            v-model="useSudo"
            active-text="sudo"
            :disabled="isRunning"
            inline-prompt
          />
        </div>

        <div v-if="useSudo" class="field wide">
          <label>sudo 密码（仅本次使用，不保存）</label>
          <el-input
            v-model="sudoPassword"
            type="password"
            show-password
            :disabled="isRunning"
            placeholder="留空则使用 sudo -n（需要服务器配置免密 sudo）"
          />
        </div>
      </div>

      <div class="hint">
        目标机需要安装 tcpdump；Linux 常用接口 <code>any</code>，macOS/BSD 用
        <code>en0</code> 等。sudo 密码只写入 SSH stdin，抓包启动后立即从界面清空。
      </div>

      <div class="form-actions">
        <div class="status-line">
          <el-tag :type="statusTagType" size="small" effect="light">{{ statusText }}</el-tag>
          <span class="metric">{{ totalPackets }} 包</span>
          <span class="metric">{{ formatSize(totalBytes) }}</span>
          <span class="metric">{{ elapsedText }}</span>
          <el-button
            v-if="status === 'done' || status === 'stopped' || status === 'error'"
            link
            size="small"
            :disabled="!displayPath"
            @click="openFolder"
          >
            打开所在文件夹
          </el-button>
        </div>
        <div class="actions">
          <el-button :disabled="isRunning" @click="clearDisplay">清空显示</el-button>
          <el-button v-if="isRunning" type="danger" plain @click="stop">停止抓包</el-button>
          <el-button v-else type="primary" :disabled="!canStart" @click="start">
            开始抓包
          </el-button>
        </div>
      </div>
    </div>

    <el-alert
      v-if="status === 'error' && message"
      :title="message"
      type="error"
      show-icon
      :closable="false"
      class="capture-error"
    />

    <div class="capture-live surface-card">
      <div class="live-toolbar">
        <span class="live-title">报文（实时摘要）</span>
        <span class="live-path" :title="displayPath">{{ displayPath || "尚未选择保存路径" }}</span>
      </div>

      <div ref="packetLogRef" class="packet-log" @scroll="onLogScroll">
        <div v-if="packetLines.length === 0" class="log-empty">
          {{ isRunning ? "等待报文..." : "开始抓包后，pcap 报文摘要会实时显示在这里" }}
        </div>
        <div v-for="(line, idx) in packetLines" :key="idx" class="pkt-line">{{ line }}</div>
      </div>

      <div v-if="stderrLines.length" class="stderr-box">
        <div class="stderr-head">
          <span>tcpdump 日志</span>
          <el-button link size="small" @click="stderrLines = []">清空</el-button>
        </div>
        <div class="stderr-lines">
          <div v-for="(line, idx) in stderrLines" :key="idx">{{ line }}</div>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped lang="scss">
.capture-panel {
  display: flex;
  flex-direction: column;
  gap: 10px;
  height: 100%;
  min-height: 0;
  padding-bottom: 14px;
  box-sizing: border-box;
}

.capture-form {
  flex-shrink: 0;
  padding: 14px 16px 12px;
}

.form-grid {
  display: grid;
  grid-template-columns: minmax(220px, 1.2fr) 160px 140px minmax(220px, 1.4fr);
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

.field-hint {
  font-size: 11px;
  color: var(--el-text-color-placeholder);
}

.full-width {
  width: 100%;
}

.path-row {
  display: flex;
  gap: 8px;
}

.path-row .el-input {
  flex: 1;
}

.hint {
  margin-top: 10px;
  font-size: 12px;
  color: var(--el-text-color-secondary);
  line-height: 1.5;
}

.hint code {
  background: var(--el-fill-color-light);
  padding: 1px 4px;
  border-radius: var(--app-radius-xs);
  font-size: 11px;
}

.form-actions {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  margin-top: 12px;
}

.status-line {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
}

.metric {
  font-family: var(--app-font-mono);
  font-size: 12px;
  color: var(--el-text-color-regular);
}

.actions {
  display: flex;
  gap: 8px;
  flex-shrink: 0;
}

.capture-error {
  flex-shrink: 0;
}

.capture-live {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
  padding: 10px 16px 12px;
}

.live-toolbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  flex-shrink: 0;
  margin-bottom: 8px;
}

.live-title {
  font-size: 13px;
  font-weight: 600;
  color: var(--el-text-color-primary);
}

.live-path {
  font-family: var(--app-font-mono);
  font-size: 11px;
  color: var(--el-text-color-secondary);
  max-width: 60%;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.packet-log {
  flex: 1;
  min-height: 0;
  overflow: auto;
  background: var(--el-fill-color-lighter);
  border: 1px solid var(--el-border-color-lighter);
  border-radius: var(--app-radius-sm);
  padding: 8px 10px;
  font-family: var(--app-font-mono);
  font-size: 12px;
  line-height: 1.6;
}

.pkt-line {
  white-space: pre-wrap;
  word-break: break-all;
  color: var(--el-text-color-regular);
}

.log-empty {
  color: var(--el-text-color-placeholder);
  font-family: var(--app-font-ui);
  padding: 12px 4px;
}

.stderr-box {
  flex-shrink: 0;
  margin-top: 8px;
  border-top: 1px dashed var(--el-border-color-lighter);
  padding-top: 6px;
}

.stderr-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  font-size: 12px;
  color: var(--el-text-color-secondary);
}

.stderr-lines {
  max-height: 90px;
  overflow: auto;
  font-family: var(--app-font-mono);
  font-size: 11px;
  line-height: 1.5;
  color: var(--el-text-color-secondary);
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
