<!--
  SessionLogsPanel — 「审计 › 会话日志」：浏览终端输出日志文件。

  日志是「设置 › 安全 › 日志审计」里开启后，由会话写出的文本文件
  `logs/<会话名>_<yyyyMMdd-HHmmss>.log`（见后端 output_log.rs）。这里只读：
  左侧按时间列出文件，右侧查看内容。

  内容按需分段加载，每段是文件里首尾相接的一段（字符边界、行首对齐都由后端按
  字节处理，见 api/audit.ts 的 auditLogRead）：
  - 打开文件先读末尾一段；
  - 「加载更早的内容」在已加载内容前面再接一段；
  - 「跟随最新」每 2 秒从已加载内容的末尾接着读。
  偏移全部来自后端，前端不从文本反推字节数——有损解码后字符数并不等于字节数。
  已加载内容超限时丢弃最早的几段（整段丢弃，偏移依然精确）。
-->
<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { useRouter } from "vue-router";
import { ElMessage } from "element-plus";
import EmptyState from "@/components/EmptyState.vue";
import { auditLogFiles, auditLogRead, formatUnixMs } from "@/api/audit";
import type { LogChunk, LogFile } from "@/api/audit";
import { openLogsDir } from "@/api/config";
import { errorMessage } from "@/utils/error";
import { formatSize } from "@/utils/format";

/** 所在标签是否显示：隐藏时不轮询，重新显示时补一次。 */
const props = defineProps<{ active: boolean }>();

const router = useRouter();

/** 打开文件 / 往前翻页时读取的字节数。 */
const CHUNK = 64 * 1024;
/** 跟随最新时每次读取的字节数（两次轮询之间的新增输出）。 */
const FOLLOW_CHUNK = 256 * 1024;
/** 跟随最新的轮询间隔（毫秒）。 */
const FOLLOW_MS = 2000;
/** 后端单次读取的上限；往前翻页时窗口放大到这个值为止。 */
const MAX_READ = 1024 * 1024;
/** 已加载内容的字符数上限：超过就丢弃最早的几段。 */
const MAX_LOADED_CHARS = 2_000_000;
/** 视图里最多渲染的行数（其余仍在已加载内容里，只是不渲染）。 */
const MAX_RENDER_LINES = 5000;
/** 单行超过这个长度就截断显示，防止一行超长输出卡住渲染。 */
const MAX_LINE_CHARS = 2000;

// --- 文件列表 --------------------------------------------------------------
const files = ref<LogFile[]>([]);
const loadingFiles = ref(false);
const filesError = ref<string | null>(null);

// --- 当前文件的内容 --------------------------------------------------------
const selectedName = ref<string | null>(null);
const selected = computed<LogFile | null>(
  () => files.value.find((f) => f.name === selectedName.value) ?? null,
);

/** 一段已加载的内容：文件中 [offset, endOffset) 这一段的文本。 */
interface Chunk {
  offset: number;
  endOffset: number;
  data: string;
}

/** 已加载的各段，按文件顺序排列、首尾相接。 */
const chunks = ref<Chunk[]>([]);
const head = computed(() => chunks.value[0]?.offset ?? 0);
const tail = computed(() => chunks.value[chunks.value.length - 1]?.endOffset ?? 0);
const text = computed(() => chunks.value.map((c) => c.data).join(""));
/** 已经加载到文件开头（没有更早的内容了）。 */
const atStart = computed(() => chunks.value.length > 0 && head.value === 0);
const fileSize = ref(0);
const loadingContent = ref(false);
const loadingOlder = ref(false);
const contentError = ref<string | null>(null);
const follow = ref(true);
const keyword = ref("");
const scroller = ref<HTMLElement | null>(null);

/** 读取序号：切换文件后，旧文件尚未返回的结果直接丢弃。 */
let seq = 0;
let timer: ReturnType<typeof setInterval> | null = null;
/** 是否有一轮跟随读取还没返回（防止两轮重叠读同一段、内容重复）。 */
let polling = false;

async function loadFiles(): Promise<void> {
  loadingFiles.value = true;
  filesError.value = null;
  try {
    files.value = await auditLogFiles();
    // 当前选中的文件没了（被删）：清掉内容区。
    if (selectedName.value && !files.value.some((f) => f.name === selectedName.value)) {
      selectedName.value = null;
      seq++;
      chunks.value = [];
    }
  } catch (e) {
    filesError.value = errorMessage(e);
  } finally {
    loadingFiles.value = false;
  }
}

function isAtBottom(): boolean {
  const el = scroller.value;
  if (!el) return true;
  return el.scrollHeight - el.scrollTop - el.clientHeight < 24;
}

function scrollToBottom(): void {
  const el = scroller.value;
  if (el) el.scrollTop = el.scrollHeight;
}

/** 已加载内容超限时丢弃最早的几段。至少保留最后一段——那是正在看的内容。 */
function dropOverflow(): void {
  let total = 0;
  for (const c of chunks.value) total += c.data.length;
  while (chunks.value.length > 1 && total > MAX_LOADED_CHARS) {
    const removed = chunks.value.shift();
    if (!removed) break;
    total -= removed.data.length;
  }
}

/** 打开 / 重新打开当前文件：读末尾一段。 */
async function loadTail(): Promise<void> {
  const name = selectedName.value;
  if (!name) return;
  const mine = ++seq;
  loadingContent.value = true;
  contentError.value = null;
  chunks.value = [];
  try {
    const chunk = await auditLogRead(name, null, CHUNK, false);
    if (mine !== seq) return;
    fileSize.value = chunk.size;
    chunks.value = [{ offset: chunk.offset, endOffset: chunk.endOffset, data: chunk.data }];
    await nextTick();
    scrollToBottom();
  } catch (e) {
    if (mine === seq) contentError.value = errorMessage(e);
  } finally {
    if (mine === seq) loadingContent.value = false;
  }
}

function openFile(name: string): void {
  if (name === selectedName.value) return;
  selectedName.value = name;
  void loadTail();
}

/**
 * 读当前已加载内容之前的一段，接到最前面。
 *
 * 后端尽量让这一段从整行开始。拿到的却是半行（`startsAtLine` 为 false）说明这一行
 * 比读取窗口还长——放大窗口再读，直到能拿到整行或到达单次读取上限；到上限仍是
 * 半行就原样接上，并在开头标注省略。
 */
async function loadOlder(): Promise<void> {
  const name = selectedName.value;
  if (!name || atStart.value || loadingOlder.value || loadingContent.value) return;
  const mine = seq;
  loadingOlder.value = true;
  // 记下加载前内容区的高度：新内容加在上方，滚动距离要跟着加上这段高度，
  // 用户正在看的那几行才不会被顶出视野。
  const el = scroller.value;
  const heightBefore = el?.scrollHeight ?? 0;
  try {
    let length = CHUNK;
    for (;;) {
      const chunk = await auditLogRead(name, head.value, length, true);
      if (mine !== seq) return;
      const wholeLine = chunk.startsAtLine || chunk.offset === 0;
      if (wholeLine || length >= MAX_READ) {
        chunks.value.unshift({
          offset: chunk.offset,
          endOffset: chunk.endOffset,
          data: wholeLine ? chunk.data : `…${chunk.data}`,
        });
        break;
      }
      length *= 4;
    }
    dropOverflow();
    await nextTick();
    if (el) el.scrollTop += el.scrollHeight - heightBefore;
  } catch (e) {
    ElMessage.error("加载更早的内容失败：" + errorMessage(e));
  } finally {
    loadingOlder.value = false;
  }
}

/** 跟随最新：从已加载内容的末尾接着读。 */
async function pollNew(): Promise<void> {
  const name = selectedName.value;
  if (!name || !follow.value || loadingContent.value || polling) return;
  polling = true;
  // 读取期间若重新打开了文件（内容已被整体替换），这一轮的结果作废，不能接到新内容后面。
  const mine = seq;
  try {
    const chunk = await auditLogRead(name, tail.value, FOLLOW_CHUNK, false);
    if (selectedName.value !== name || mine !== seq) return;
    // 文件比已加载的还短：被截短或替换了，重新读末尾。
    if (chunk.size < tail.value) {
      await loadTail();
      return;
    }
    fileSize.value = chunk.size;
    if (chunk.endOffset > tail.value) {
      // 追加之前当场判断用户是否停在底部：停在底部才跟着滚到底；正在往上翻看
      // 旧内容时不打断。不用滚动事件来维护这个状态——事件是异步派发的，用户
      // 刚滚上去、事件还没到时恰好有新内容，就会被拉回底部。
      const wasAtBottom = isAtBottom();
      const last = chunks.value[chunks.value.length - 1];
      // 接在最后一段后面：最后一段不大就直接并进去，免得跟随模式下段数越攒越多。
      if (last && last.endOffset === chunk.offset && last.data.length < CHUNK) {
        last.data += chunk.data;
        last.endOffset = chunk.endOffset;
      } else {
        chunks.value.push({
          offset: chunk.offset,
          endOffset: chunk.endOffset,
          data: chunk.data,
        });
      }
      dropOverflow();
      if (wasAtBottom) {
        await nextTick();
        scrollToBottom();
      }
    }
  } catch {
    // 文件可能在两轮之间被删掉：忽略这一轮，刷新文件列表时会反映出来。
  } finally {
    polling = false;
  }
}

/** 重新打开「跟随最新」：立即追到最新并滚到底。 */
async function resumeFollow(): Promise<void> {
  await pollNew();
  // 没有新内容时 pollNew 不会滚动，这里补一次，保证打开开关后视图一定在最新处。
  await nextTick();
  scrollToBottom();
}

async function openDir(): Promise<void> {
  try {
    await openLogsDir();
  } catch (e) {
    ElMessage.error("打开日志目录失败：" + errorMessage(e));
  }
}

function goSettings(): void {
  void router.push({ name: "settings", query: { tab: "security" } });
}

watch(follow, (v) => {
  if (v) void resumeFollow();
});

// 切回本标签：刷新文件列表，并把离开期间新增的内容补上。
watch(
  () => props.active,
  (v) => {
    if (!v) return;
    void loadFiles();
    if (selectedName.value) void pollNew();
  },
);

// --- 渲染 ------------------------------------------------------------------
interface LineSeg {
  text: string;
  hit: boolean;
}
interface ViewLine {
  segs: LineSeg[];
}

/** 把一行按关键字命中情况切成片段（渲染时给命中的部分加底色）。 */
function segments(line: string, kw: string): LineSeg[] {
  if (!kw) return [{ text: line, hit: false }];
  const lower = line.toLowerCase();
  const segs: LineSeg[] = [];
  let from = 0;
  for (;;) {
    const i = lower.indexOf(kw, from);
    if (i < 0) {
      if (from < line.length) segs.push({ text: line.slice(from), hit: false });
      break;
    }
    if (i > from) segs.push({ text: line.slice(from, i), hit: false });
    segs.push({ text: line.slice(i, i + kw.length), hit: true });
    from = i + kw.length;
  }
  return segs;
}

/** 拆成行，丢掉末尾换行之后那个空串；有关键字时只留包含它的行。 */
const matchedLines = computed<string[]>(() => {
  const kw = keyword.value.trim().toLowerCase();
  const all = text.value.split("\n");
  if (all.length > 0 && all[all.length - 1] === "") all.pop();
  return kw ? all.filter((l) => l.toLowerCase().includes(kw)) : all;
});

/** 视图里的行：只渲染最后 MAX_RENDER_LINES 行。 */
const viewLines = computed<ViewLine[]>(() => {
  const kw = keyword.value.trim().toLowerCase();
  const lines = matchedLines.value;
  const skipped = Math.max(0, lines.length - MAX_RENDER_LINES);
  return lines.slice(skipped).map((l) => {
    const shown = l.length > MAX_LINE_CHARS ? `${l.slice(0, MAX_LINE_CHARS)}…` : l;
    return { segs: segments(shown, kw) };
  });
});

/** 因渲染上限没显示出来的行数（提示用）。 */
const hiddenLines = computed(() => matchedLines.value.length - viewLines.value.length);

const modifiedLabel = computed(() => formatUnixMs(selected.value?.modified ?? null));

onMounted(() => {
  void loadFiles();
  timer = setInterval(() => {
    // 标签隐藏（停在另一个标签上）时不轮询。
    if (props.active && !document.hidden) void pollNew();
  }, FOLLOW_MS);
});
onBeforeUnmount(() => {
  if (timer) clearInterval(timer);
});
</script>

<template>
  <div class="session-logs">
    <!-- 左：日志文件列表 -->
    <div class="sl-list">
      <div class="sl-list-head">
        <span>日志文件</span>
        <span class="sl-list-actions">
          <el-tooltip content="刷新" placement="bottom">
            <el-button link size="small" :icon="'Refresh'" :loading="loadingFiles" @click="void loadFiles()" />
          </el-tooltip>
          <el-tooltip content="在文件管理器中打开日志目录" placement="bottom">
            <el-button link size="small" :icon="'FolderOpened'" @click="void openDir()" />
          </el-tooltip>
        </span>
      </div>
      <div v-loading="loadingFiles" class="sl-list-body">
        <EmptyState
          v-if="filesError"
          icon="Warning"
          size="sm"
          title="读取失败"
          :description="filesError"
        >
          <el-button link type="primary" @click="void loadFiles()">重试</el-button>
        </EmptyState>
        <EmptyState
          v-else-if="files.length === 0 && !loadingFiles"
          icon="Document"
          size="sm"
          title="还没有日志文件"
          description="开启「终端输出日志」后，新连接的会话会自动把屏幕输出记成日志文件"
        >
          <el-button link type="primary" @click="goSettings">前往设置</el-button>
        </EmptyState>
        <template v-else>
          <div
            v-for="f in files"
            :key="f.name"
            class="sl-file"
            :class="{ active: f.name === selectedName }"
            role="button"
            tabindex="0"
            :title="f.name"
            @click="openFile(f.name)"
            @keydown.enter.prevent="openFile(f.name)"
          >
            <div class="sl-file-name">{{ f.session }}</div>
            <div class="sl-file-meta">
              <span>{{ f.startedAt ?? f.name }}</span>
              <span>{{ formatSize(f.size) }}</span>
            </div>
          </div>
        </template>
      </div>
    </div>

    <!-- 右：内容 -->
    <div class="sl-viewer">
      <EmptyState
        v-if="!selected"
        icon="Document"
        size="lg"
        title="选择左侧的日志文件查看内容"
        description="日志记录的是会话期间屏幕上实际出现的文本（已去掉颜色和控制字符）"
      />
      <template v-else>
        <div class="sl-viewer-head">
          <div class="sl-file-title" :title="selected.name">
            <span class="sl-file-session">{{ selected.session }}</span>
            <span class="sl-file-sub">
              {{ selected.startedAt ?? "" }} · 最后写入 {{ modifiedLabel }} ·
              已加载 {{ formatSize(tail - head) }} / {{ formatSize(fileSize) }}
            </span>
          </div>
          <el-input
            v-model="keyword"
            clearable
            size="small"
            placeholder="过滤包含…的行"
            class="sl-kw"
          />
          <el-switch v-model="follow" size="small" active-text="跟随最新" />
        </div>
        <div class="sl-viewer-tools">
          <el-button
            link
            type="primary"
            size="small"
            :icon="'Top'"
            :disabled="atStart"
            :loading="loadingOlder"
            @click="void loadOlder()"
          >
            {{ atStart ? "已经是文件开头" : "加载更早的内容" }}
          </el-button>
          <span class="sl-hint">
            <template v-if="keyword.trim()">匹配 {{ matchedLines.length }} 行</template>
            <template v-else>共 {{ matchedLines.length }} 行</template>
            <template v-if="hiddenLines > 0">（只显示最后 {{ MAX_RENDER_LINES }} 行）</template>
          </span>
        </div>
        <div ref="scroller" v-loading="loadingContent" class="sl-content">
          <EmptyState
            v-if="contentError"
            icon="Warning"
            size="sm"
            title="读取失败"
            :description="contentError"
          >
            <el-button link type="primary" @click="void loadTail()">重试</el-button>
          </EmptyState>
          <EmptyState
            v-else-if="!loadingContent && viewLines.length === 0"
            size="sm"
            :icon="keyword.trim() ? 'Search' : 'Document'"
            :title="keyword.trim() ? '没有匹配的行' : '日志文件是空的'"
          />
          <!-- 注意：行元素必须首尾相接写在一行里——<pre> 会把标签之间的换行符原样渲染成空行 -->
          <pre v-else class="sl-pre"><span v-for="(line, i) in viewLines" :key="i" class="sl-line"><span v-for="(seg, j) in line.segs" :key="j" :class="{ hit: seg.hit }">{{ seg.text }}</span></span></pre>
        </div>
      </template>
    </div>
  </div>
</template>

<style scoped lang="scss">
.session-logs {
  display: flex;
  height: 100%;
  min-height: 0;
  background: var(--el-bg-color);
}

/* 左：文件列表 */
.sl-list {
  width: 280px;
  flex-shrink: 0;
  display: flex;
  flex-direction: column;
  min-height: 0;
  border-right: 1px solid var(--el-border-color-lighter);
  background: var(--el-bg-color-overlay);
}
.sl-list-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 6px 8px 6px 12px;
  border-bottom: 1px solid var(--el-border-color-lighter);
  font-size: 13px;
  font-weight: 600;
  color: var(--el-text-color-primary);
  flex-shrink: 0;
}
.sl-list-actions {
  display: inline-flex;
  gap: 2px;
}
.sl-list-body {
  flex: 1;
  min-height: 0;
  overflow-y: auto;
}
.sl-file {
  padding: 7px 12px;
  border-bottom: 1px solid var(--el-border-color-extra-light);
  cursor: pointer;
  transition: background-color 0.12s ease;
}
.sl-file:hover {
  background: var(--el-fill-color-light);
}
.sl-file.active {
  background: var(--el-color-primary-light-9);
  box-shadow: inset 3px 0 0 var(--el-color-primary);
}
.sl-file:focus-visible {
  outline: none;
  box-shadow: inset 0 0 0 2px var(--el-color-primary-light-5);
}
.sl-file-name {
  font-size: 13px;
  font-weight: 500;
  color: var(--el-text-color-primary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.sl-file-meta {
  display: flex;
  justify-content: space-between;
  gap: 8px;
  margin-top: 1px;
  font-size: 11px;
  color: var(--el-text-color-secondary);
  font-family: var(--app-font-mono);
}
.sl-file-meta span:first-child {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

/* 右：内容 */
.sl-viewer {
  flex: 1;
  min-width: 0;
  min-height: 0;
  display: flex;
  flex-direction: column;
}
.sl-viewer-head {
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 8px 12px;
  border-bottom: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.sl-file-title {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 1px;
}
.sl-file-session {
  font-size: 13px;
  font-weight: 600;
  color: var(--el-text-color-primary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.sl-file-sub {
  font-size: 11px;
  color: var(--el-text-color-secondary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.sl-kw {
  width: 180px;
  flex-shrink: 0;
}
.sl-viewer-tools {
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 4px 12px;
  border-bottom: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.sl-hint {
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.sl-content {
  flex: 1;
  min-height: 0;
  overflow: auto;
}
.sl-pre {
  margin: 0;
  padding: 8px 0 16px;
  font-family: var(--app-font-mono);
  font-size: 12px;
  line-height: 1.55;
  color: var(--el-text-color-primary);
}
.sl-line {
  display: block;
  min-height: 1.55em;
  padding: 0 12px;
  white-space: pre-wrap;
  word-break: break-all;
}
.sl-line:hover {
  background: var(--el-fill-color-light);
}
.sl-line .hit {
  background: var(--el-color-warning-light-7);
  color: var(--el-color-black);
  border-radius: 2px;
}
</style>
