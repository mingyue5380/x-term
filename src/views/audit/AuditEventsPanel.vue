<!--
  AuditEventsPanel — 「审计 › 操作记录」：谁在什么时候对什么做了什么、结果如何。

  数据来自后端 audit_events 表（只追加；各处的写入点见 src-tauri/src/audit.rs）。
  - 筛选：时间范围 / 分类 / 结果 / 操作对象 / 关键字，改动即重新查询。
  - 自动刷新：每 5 秒静默拉一次第一页，只把比当前最新记录更新的条目插到顶部
    ——记录不可变，所以已加载的旧页不会被刷掉。
  - 「加载更早的记录」按 id 游标向下翻页。
  - 点一行打开详情抽屉（全部字段 + 详情 JSON）。
  - 导出（CSV / JSON）按当前筛选条件导出全部记录；清空需二次确认。
-->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { useRouter } from "vue-router";
import { save } from "@tauri-apps/plugin-dialog";
import { ElMessage, ElMessageBox } from "element-plus";
import EmptyState from "@/components/EmptyState.vue";
import {
  AUDIT_CATEGORIES,
  approvalLabel,
  auditClear,
  auditExport,
  auditList,
  auditTargets,
  categoryLabel,
  categoryTagType,
  formatAuditTime,
  formatAuditTimeFull,
  formatDuration,
  resultLabel,
  resultTagType,
  sourceLabel,
} from "@/api/audit";
import type { AuditCategory, AuditEvent, AuditFilter } from "@/api/audit";
import { errorMessage } from "@/utils/error";

const router = useRouter();

/** 所在标签是否显示：隐藏时不自动刷新，重新显示时补一次。 */
const props = defineProps<{ active: boolean }>();

/** 每页条数；后端单次查询的上限是 1000。 */
const PAGE_SIZE = 200;
/** 自动刷新间隔（毫秒）。 */
const REFRESH_MS = 5000;

type RangeKey = "1h" | "today" | "7d" | "30d" | "all";

const range = ref<RangeKey>("7d");
const categories = ref<AuditCategory[]>([]);
const result = ref<string>("");
const target = ref<string>("");
const keyword = ref("");

const items = ref<AuditEvent[]>([]);
const total = ref(0);
const hasMore = ref(false);
const loading = ref(false);
const loadingMore = ref(false);
const error = ref<string | null>(null);
const autoRefresh = ref(true);
/** 筛选下拉「对象」的候选：最近出现过的操作对象。 */
const targets = ref<string[]>([]);

const selected = ref<AuditEvent | null>(null);
const detailOpen = ref(false);

/** 第一页请求序号：筛选条件连续变化时，只采用最后一次请求的结果。 */
let seq = 0;
/**
 * 筛选条件的代号：每次重新查询第一页（改筛选 / 手动刷新 / 清空后）时加一。
 * 「加载更早的记录」据此判断自己拿到的结果是否已经过期。
 */
let pageGen = 0;
/** 自动刷新请求序号：自动刷新与上面的序号互不干扰。 */
let quietSeq = 0;

/** 时间范围 → 起始时间（UTC ISO，与后端 ts 同格式，可按字符串比较）。 */
function sinceOf(r: RangeKey): string | undefined {
  const now = new Date();
  switch (r) {
    case "1h":
      return new Date(now.getTime() - 3600_000).toISOString();
    case "today":
      return new Date(now.getFullYear(), now.getMonth(), now.getDate()).toISOString();
    case "7d":
      return new Date(now.getTime() - 7 * 86_400_000).toISOString();
    case "30d":
      return new Date(now.getTime() - 30 * 86_400_000).toISOString();
    default:
      return undefined;
  }
}

function buildFilter(beforeId?: number): AuditFilter {
  return {
    categories: categories.value.length > 0 ? categories.value : undefined,
    result: result.value || undefined,
    target: target.value || undefined,
    keyword: keyword.value.trim() || undefined,
    since: sinceOf(range.value),
    beforeId,
    limit: PAGE_SIZE,
  };
}

/**
 * 查询第一页。
 *
 * - 普通查询（改筛选 / 手动刷新 / 清空后）：整页替换。
 * - 自动刷新（`quiet`）：不显示加载状态，只把比当前最新记录更新的条目插到顶部，
 *   已加载的内容原样保留（用户可能已经翻到很早的记录）。
 *
 * 两类请求各用各的序号，互不使对方过期：自动刷新不会打断正在进行的「加载更早的
 * 记录」，改筛选也不会让一次自动刷新把新结果接到旧筛选条件的记录上（它靠
 * `pageGen` 发现筛选条件变过）。
 */
async function loadFirst(quiet = false): Promise<void> {
  let mine: number;
  let gen: number;
  if (quiet) {
    mine = ++quietSeq;
    gen = pageGen;
  } else {
    mine = ++seq;
    gen = ++pageGen;
    loading.value = true;
    error.value = null;
  }
  try {
    const page = await auditList(buildFilter());
    if (quiet) {
      if (mine !== quietSeq || gen !== pageGen) return;
      if (items.value.length > 0) {
        const topId = items.value[0].id;
        items.value = [...page.items.filter((e) => e.id > topId), ...items.value];
        // 列表本来是空的（或上一次查询没有结果）：这次按整页处理。
      } else {
        items.value = page.items;
        hasMore.value = page.hasMore;
      }
      total.value = page.total;
      return;
    }
    if (mine !== seq) return;
    items.value = page.items;
    total.value = page.total;
    hasMore.value = page.hasMore;
  } catch (e) {
    // 自动刷新失败不打扰用户：稍后会自己重试。
    if (!quiet && mine === seq) error.value = errorMessage(e);
  } finally {
    if (!quiet && mine === seq) loading.value = false;
  }
}

/** 再取一页更早的记录接在后面（游标是当前最后一条的 id）。 */
async function loadMore(): Promise<void> {
  const last = items.value[items.value.length - 1];
  if (!last || loadingMore.value || loading.value) return;
  const mine = seq;
  const gen = pageGen;
  loadingMore.value = true;
  try {
    const page = await auditList(buildFilter(last.id));
    // 期间改过筛选条件：这一页属于旧条件，丢弃。
    if (mine !== seq || gen !== pageGen) return;
    items.value = [...items.value, ...page.items];
    hasMore.value = page.hasMore;
  } catch (e) {
    ElMessage.error("加载更多失败：" + errorMessage(e));
  } finally {
    loadingMore.value = false;
  }
}

function reload(): void {
  void loadFirst();
}

async function loadTargets(): Promise<void> {
  try {
    targets.value = await auditTargets();
  } catch {
    /* 候选列表只是辅助，读不到不影响查询 */
  }
}

// 筛选条件变化即重新查询（关键字回车 / 清空时单独触发，见模板）。
watch([range, categories, result, target], reload);

function openDetail(row: AuditEvent): void {
  selected.value = row;
  detailOpen.value = true;
}

const prettyDetail = computed(() => {
  const raw = selected.value?.detail;
  if (!raw) return "";
  try {
    return JSON.stringify(JSON.parse(raw), null, 2);
  } catch {
    return raw;
  }
});

async function copyText(text: string): Promise<void> {
  try {
    await navigator.clipboard?.writeText(text);
    ElMessage.success("已复制");
  } catch {
    ElMessage.warning("复制失败（剪贴板未授权）");
  }
}

/** 导出当前筛选条件下的全部记录（不分页）。 */
async function exportAs(fmt: "json" | "csv"): Promise<void> {
  const picked = await save({
    title: "导出审计记录",
    defaultPath: `xterm-audit-${new Date().toISOString().slice(0, 10)}.${fmt}`,
    filters: [{ name: fmt === "csv" ? "CSV 文件" : "JSON 文件", extensions: [fmt] }],
  });
  if (typeof picked !== "string" || !picked) return; // 用户取消
  try {
    const n = await auditExport(picked, fmt, buildFilter());
    ElMessage.success(`已导出 ${n} 条记录`);
  } catch (e) {
    ElMessage.error("导出失败：" + errorMessage(e));
  }
}

async function clearAll(): Promise<void> {
  try {
    await ElMessageBox.confirm(
      "将删除本机的全部审计记录（不受当前筛选影响），删除后无法恢复。清空这个操作本身会留下一条记录。确定继续吗？",
      "清空审计记录",
      { type: "warning", confirmButtonText: "清空", cancelButtonText: "取消" },
    );
  } catch {
    return;
  }
  try {
    const n = await auditClear();
    ElMessage.success(`已清空 ${n} 条记录`);
    selected.value = null;
    detailOpen.value = false;
    await loadFirst();
    await loadTargets();
  } catch (e) {
    ElMessage.error("清空失败：" + errorMessage(e));
  }
}

function goSettings(): void {
  void router.push({ name: "settings", query: { tab: "security" } });
}

/** 审批方式的标签颜色：人工确认 / 自动放行是正常路径，拦截用红色，其余（拒绝、超时）用黄色。 */
function approvalTagType(approval: string): "success" | "warning" | "info" | "danger" {
  switch (approval) {
    case "auto":
      return "success";
    case "manual":
      return "info";
    case "blocked":
      return "danger";
    default:
      return "warning";
  }
}

// 切回本标签：把离开期间的新记录补到顶部。
watch(
  () => props.active,
  (v) => {
    if (v) void loadFirst(true);
  },
);

let timer: ReturnType<typeof setInterval> | null = null;
onMounted(() => {
  void loadFirst();
  void loadTargets();
  timer = setInterval(() => {
    // 停在别的标签上、或第一页正在（重新）加载时不自动刷新。
    if (props.active && autoRefresh.value && !loading.value && !document.hidden) {
      void loadFirst(true);
    }
  }, REFRESH_MS);
});
onBeforeUnmount(() => {
  if (timer) clearInterval(timer);
});
</script>

<template>
  <div class="audit-events">
    <div class="ae-toolbar">
      <el-radio-group v-model="range" size="small">
        <el-radio-button value="1h" title="近 1 小时">1h</el-radio-button>
        <el-radio-button value="today" title="今天">今天</el-radio-button>
        <el-radio-button value="7d" title="近 7 天">7天</el-radio-button>
        <el-radio-button value="30d" title="近 30 天">30天</el-radio-button>
        <el-radio-button value="all" title="全部">全部</el-radio-button>
      </el-radio-group>
      <el-select
        v-model="categories"
        multiple
        collapse-tags
        collapse-tags-tooltip
        clearable
        size="small"
        placeholder="全部类型"
        class="ae-cats"
      >
        <el-option v-for="c in AUDIT_CATEGORIES" :key="c.value" :label="c.label" :value="c.value" />
      </el-select>
      <el-select v-model="result" clearable size="small" placeholder="结果" class="ae-result">
        <el-option label="成功" value="ok" />
        <el-option label="失败" value="error" />
        <el-option label="被拒绝" value="rejected" />
        <el-option label="已取消" value="cancelled" />
      </el-select>
      <el-select
        v-model="target"
        clearable
        filterable
        size="small"
        placeholder="对象"
        class="ae-target"
      >
        <el-option v-for="t in targets" :key="t" :label="t" :value="t" />
      </el-select>
      <el-input
        v-model="keyword"
        clearable
        size="small"
        placeholder="搜索命令 / 摘要（回车）"
        class="ae-kw"
        style="min-width: 150px"
        @keyup.enter="reload"
        @clear="reload"
      />
      <span class="ae-total">{{ total }} 条</span>
      <el-switch v-model="autoRefresh" size="small" active-text="自动刷新" />
      <el-button size="small" :icon="'Refresh'" :loading="loading" title="刷新" @click="reload" />
      <el-dropdown trigger="click" @command="(fmt: 'json' | 'csv') => void exportAs(fmt)">
        <el-button size="small" :icon="'Download'">
          导出
          <el-icon class="el-icon--right"><ArrowDown /></el-icon>
        </el-button>
        <template #dropdown>
          <el-dropdown-menu>
            <el-dropdown-item command="csv">CSV（Excel 可直接打开）</el-dropdown-item>
            <el-dropdown-item command="json">JSON</el-dropdown-item>
          </el-dropdown-menu>
        </template>
      </el-dropdown>
      <el-button size="small" type="danger" plain @click="clearAll">清空</el-button>
    </div>

    <div v-loading="loading" class="ae-table-wrap">
      <el-table
        :data="items"
        size="small"
        height="100%"
        class="ae-table"
        @row-click="openDetail"
      >
        <template #empty>
          <EmptyState v-if="error" icon="Warning" title="读取失败" :description="error">
            <el-button plain :icon="'Refresh'" @click="reload">重试</el-button>
          </EmptyState>
          <EmptyState
            v-else-if="!loading"
            icon="Tickets"
            title="暂无记录"
            description="这里记录 AI 工具调用、外部 MCP 调用、终端命令、SQL 执行和安全事件。可以调整时间范围，或在设置里修改记录范围"
          >
            <el-button link type="primary" @click="goSettings">打开审计设置</el-button>
          </EmptyState>
        </template>
        <!-- 列的顺序按重要程度排：窗口窄时表格横向滚动，被挤出视野的是靠后的次要列 -->
        <el-table-column label="时间" width="124">
          <template #default="{ row }">
            <span class="ae-time" :title="formatAuditTimeFull(row.ts)">
              {{ formatAuditTime(row.ts) }}
            </span>
          </template>
        </el-table-column>
        <el-table-column label="类型" width="104">
          <template #default="{ row }">
            <el-tag size="small" effect="plain" :type="categoryTagType(row.category)">
              {{ categoryLabel(row.category) }}
            </el-tag>
          </template>
        </el-table-column>
        <el-table-column label="内容" min-width="240">
          <template #default="{ row }">
            <span class="ae-summary" :title="row.summary">{{ row.summary }}</span>
          </template>
        </el-table-column>
        <el-table-column label="对象" width="140" show-overflow-tooltip>
          <template #default="{ row }">
            <span class="ae-target-cell">{{ row.target }}</span>
          </template>
        </el-table-column>
        <el-table-column label="结果" width="78">
          <template #default="{ row }">
            <el-tag size="small" :type="resultTagType(row.result)">
              {{ resultLabel(row.result) }}
            </el-tag>
          </template>
        </el-table-column>
        <el-table-column label="审批" width="92">
          <template #default="{ row }">
            <el-tag v-if="row.approval" size="small" effect="plain" :type="approvalTagType(row.approval)">
              {{ approvalLabel(row.approval) }}
            </el-tag>
            <span v-else class="ae-none">-</span>
          </template>
        </el-table-column>
        <el-table-column label="来源" width="112">
          <template #default="{ row }">
            <span class="ae-source">{{ sourceLabel(row.source) }}</span>
          </template>
        </el-table-column>
        <el-table-column label="耗时" width="80" align="right">
          <template #default="{ row }">
            <span class="ae-duration">{{ formatDuration(row.durationMs) }}</span>
          </template>
        </el-table-column>
      </el-table>
    </div>

    <div v-if="hasMore" class="ae-more">
      <el-button link type="primary" :loading="loadingMore" @click="loadMore">
        加载更早的记录
      </el-button>
    </div>

    <!-- 详情抽屉 -->
    <el-drawer v-model="detailOpen" size="560px" append-to-body :with-header="false">
      <template v-if="selected">
        <div class="ae-d-head">
          <div class="ae-d-title">
            <el-tag size="small" :type="categoryTagType(selected.category)">
              {{ categoryLabel(selected.category) }}
            </el-tag>
            <span class="ae-d-action">{{ selected.action }}</span>
            <el-tag size="small" :type="resultTagType(selected.result)">
              {{ resultLabel(selected.result) }}
            </el-tag>
          </div>
          <el-button link :icon="'Close'" title="关闭" @click="detailOpen = false" />
        </div>

        <el-descriptions :column="1" border size="small" class="ae-d-desc">
          <el-descriptions-item label="时间">
            {{ formatAuditTimeFull(selected.ts) }}
          </el-descriptions-item>
          <el-descriptions-item label="来源">
            {{ sourceLabel(selected.source) }}
            <span class="ae-d-raw">{{ selected.source }}</span>
          </el-descriptions-item>
          <el-descriptions-item label="对象">{{ selected.target }}</el-descriptions-item>
          <el-descriptions-item v-if="selected.approval" label="审批">
            {{ approvalLabel(selected.approval) }}
          </el-descriptions-item>
          <el-descriptions-item v-if="selected.durationMs !== null" label="耗时">
            {{ formatDuration(selected.durationMs) }}
          </el-descriptions-item>
          <el-descriptions-item label="记录 ID">#{{ selected.id }}</el-descriptions-item>
        </el-descriptions>

        <div class="ae-d-section-title">
          摘要
          <el-button link size="small" :icon="'CopyDocument'" @click="void copyText(selected.summary)">
            复制
          </el-button>
        </div>
        <pre class="ae-d-pre">{{ selected.summary }}</pre>

        <template v-if="selected.detail">
          <div class="ae-d-section-title">
            详情
            <el-button
              link
              size="small"
              :icon="'CopyDocument'"
              @click="void copyText(selected.detail ?? '')"
            >
              复制
            </el-button>
          </div>
          <pre class="ae-d-pre">{{ prettyDetail }}</pre>
        </template>

        <div class="ae-d-foot">
          命令、SQL 与参数只留存开头部分，其中密码类的字段已打码。
        </div>
      </template>
    </el-drawer>
  </div>
</template>

<style scoped lang="scss">
.audit-events {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
}

/* 筛选栏：空间不够时自动换行 */
.ae-toolbar {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 8px;
  flex-shrink: 0;
  padding: 0 0 10px;
}
/* 各控件的宽度按 1200 宽窗口能排成一行来定；更窄时整行自动换行。 */
.ae-cats {
  width: 132px;
}
.ae-result {
  width: 84px;
}
.ae-target {
  width: 122px;
}
.ae-kw {
  width: 190px;
}
/* 条数与其后的操作靠右 */
.ae-total {
  margin-left: auto;
  font-size: 12px;
  color: var(--el-text-color-secondary);
  white-space: nowrap;
}

.ae-table-wrap {
  flex: 1;
  min-height: 0;
}
.ae-table {
  cursor: pointer;
}
.ae-time {
  font-family: var(--app-font-mono);
  font-size: 12px;
  color: var(--el-text-color-regular);
}
.ae-source,
.ae-target-cell {
  font-size: 12px;
}
.ae-summary {
  display: block;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-family: var(--app-font-mono);
  font-size: 12px;
  color: var(--el-text-color-primary);
}
.ae-duration {
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.ae-none {
  color: var(--el-text-color-placeholder);
}

.ae-more {
  display: flex;
  justify-content: center;
  padding: 6px 0;
  flex-shrink: 0;
}

/* 详情抽屉 */
.ae-d-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  margin-bottom: 12px;
}
.ae-d-title {
  display: flex;
  align-items: center;
  gap: 8px;
  min-width: 0;
}
.ae-d-action {
  font-family: var(--app-font-mono);
  font-size: 14px;
  font-weight: 600;
  color: var(--el-text-color-primary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.ae-d-raw {
  margin-left: 6px;
  font-family: var(--app-font-mono);
  font-size: 11px;
  color: var(--el-text-color-placeholder);
}
.ae-d-desc {
  margin-bottom: 14px;
}
.ae-d-section-title {
  display: flex;
  align-items: center;
  gap: 6px;
  margin: 10px 0 6px;
  font-size: 13px;
  font-weight: 600;
  color: var(--el-text-color-primary);
}
.ae-d-pre {
  margin: 0;
  padding: 10px 12px;
  max-height: 320px;
  overflow: auto;
  background: var(--el-fill-color-light);
  border: 1px solid var(--el-border-color-lighter);
  border-radius: var(--app-radius-sm);
  font-family: var(--app-font-mono);
  font-size: 12px;
  line-height: 1.6;
  white-space: pre-wrap;
  word-break: break-all;
  color: var(--el-text-color-primary);
}
.ae-d-foot {
  margin-top: 14px;
  font-size: 12px;
  line-height: 1.6;
  color: var(--el-text-color-secondary);
}
</style>
