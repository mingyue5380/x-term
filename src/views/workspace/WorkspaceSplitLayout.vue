<script setup lang="ts">
/**
 * 工作区分屏：每个标签组一个面板（自己的标签条 + 工具 + 内容区）。
 *
 * 结构与交互对齐桌面终端/阅读器的分栏习惯：
 * - 骨架：SplitLayout 只渲染布局几何，叶子 = 标签组（store 的 groups）；
 *   每个叶子里的 `.ws-group` 由 flex 直接布局（标签条 38px + 内容区），
 *   分隔条拖拽时面板随骨架即时变化。
 * - 内容：**所有页签平铺常驻挂载**在骨架之上的同一层（key = tab.id），按
 *   "所属标签组的内容区"几何绝对定位。页签在标签组之间移动只改几何，
 *   不会卸载重建终端（xterm 实例与回滚缓冲保留）。
 * - 拖拽：TabBar 用 Pointer Events 驱动，这里统一计算落点——
 *     指针在标签条上 → 插入线（本条自己发起的拖拽由 TabBar 画，跨条由
 *     这里通过 dropIndex 下发）；指针在终端内容区 → 半透明高亮那一侧，
 *     松手在该侧新建标签组（多个终端页同屏显示）。
 * - 跨窗口：页签可以拖出窗口成为独立窗口，或拖到另一个窗口上并入它。落点
 *     判定与松手检测在后端（鼠标离开窗口后网页未必还收得到指针事件）；
 *     本组件负责把拖走的页签序列化交接、把拖来的页签按落点接管。
 */
import {
  computed,
  inject,
  nextTick,
  onActivated,
  onBeforeUnmount,
  onMounted,
  reactive,
  ref,
  watch,
} from "vue";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { SplitBranchNode, SplitDirection } from "@/utils/splitLayout";
import SplitLayout from "@/views/workspace/SplitLayout.vue";
import TabBar, { type TabBarItem } from "@/components/TabBar.vue";
import * as windowsApi from "@/api/windows";
import type {
  TabAdoptPayload,
  TabDragTargetPayload,
  TabDropHit,
} from "@/api/windows";
import {
  snapshotTab,
  useTerminalsStore,
  type TerminalTab,
  type WorkspaceGroup,
} from "@/stores/terminals";

/** 拖拽落点：某个标签条的第 N 个位置，或某个标签组内容区的某一侧。 */
export type WorkspaceDropTarget =
  | { kind: "strip"; groupId: string; index: number }
  | { kind: "body"; groupId: string; dir: SplitDirection; before: boolean };

const terminals = useTerminalsStore();
const rootRef = ref<HTMLElement | null>(null);
/** Workspace 注入：页签是否正忙（ZMODEM 传输中）。忙的页签不允许离开窗口。 */
const isTabBusy = inject<((tab: TerminalTab) => boolean) | null>("xterm:isTabBusy", null);
/** 本窗口 label：后端不会把发起拖拽的窗口报成目标，这里再挡一道。 */
const myLabel = windowsApi.currentWindowLabel();

/** 按布局顺序显示的标签组。 */
const groups = computed(() => terminals.visibleGroups);
const isSplit = computed(() => groups.value.length > 1);

// --- 页签 → TabBar 数据 -----------------------------------------------------

function toItem(t: TerminalTab): TabBarItem {
  return {
    key: t.id,
    // 重命名（右键菜单）只覆盖本页签的显示标题；displayTitle 已处理回退。
    title: t.displayTitle,
    // 监控 / 文件树页签无连接状态语义：用图标区分、不显示状态圆点。
    icon:
      t.kind === "monitor" ? "DataLine" : t.kind === "files" ? "FolderOpened" : undefined,
    hideDot: t.kind !== "terminal",
    connecting: t.connecting,
    disconnected: t.disconnected,
    // 「复制」/「复制 SSH 通道」：仅终端页签；按活动窗格的会话判断（页签
    // 内合并了其它会话的窗格时，tab.session 可能已不是活动窗格的会话）。
    duplicable: t.kind === "terminal" && t.activeSession.protocol === "ssh",
    cloneable:
      t.kind === "terminal" &&
      t.activeSession.protocol === "ssh" &&
      t.panes.some(
        (p) =>
          p.session.id === t.activeSession.id &&
          !!p.instanceId &&
          !p.disconnected
      ),
    renamable: true,
    // 「断开连接」：存在已连接窗格，且没有连接中/重连中的窗格。
    disconnectable:
      t.kind === "terminal" &&
      !t.panes.some((p) => p.connecting || p.reconnecting) &&
      t.panes.some((p) => !!p.instanceId && !p.disconnected),
    // 「连接」：任一窗格已断开。
    connectable: t.kind === "terminal" && t.panes.some((p) => p.disconnected),
  };
}
function groupById(groupId: string): WorkspaceGroup | undefined {
  return terminals.groups.find((g) => g.id === groupId);
}

/** 各标签组的 TabBar 数据与当前页签（computed：页签/连接状态变化时才重算）。 */
const groupViews = computed(() => {
  const items: Record<string, TabBarItem[]> = {};
  const active: Record<string, TerminalTab | undefined> = {};
  for (const g of terminals.visibleGroups) {
    const tabs = terminals.groupTabs(g.id);
    items[g.id] = tabs.map(toItem);
    active[g.id] = tabs.find((t) => t.id === g.activeTabId);
  }
  return { items, active };
});

const emit = defineEmits<{
  (e: "select", tabId: string): void;
  (e: "close", tabId: string): void;
  (e: "command", cmd: string, tabId: string): void;
  /** 按下标签组内的终端内容：把焦点交给该组（快捷键/工具作用于它）。 */
  (e: "tabMouseDown", tabId: string): void;
  /** 面板工具：本地终端 / 重连 / 更多（作用于该标签组当前页签）。 */
  (e: "openLocal", groupId: string): void;
  (e: "reconnect", groupId: string): void;
  (e: "more", cmd: string, groupId: string): void;
}>();

defineSlots<{
  tab(props: { tab: TerminalTab }): unknown;
  empty(): unknown;
}>();

// --- 内容层几何 -------------------------------------------------------------
// 页签内容层按"所属标签组内容区"的矩形绝对定位。几何用 **带 px 的字符串**：
// Vue 的 :style 不会给数字补单位，不带单位的 left/width 会被浏览器丢弃。

// Record 类型带索引签名，可直接作为 :style 绑定（普通 interface 不行）。
const bodyGeom = reactive<Record<string, Record<string, string>>>({});
let ro: ResizeObserver | null = null;

function recalc() {
  const root = rootRef.value;
  if (!root) return;
  const base = root.getBoundingClientRect();
  // 隐藏（切走页面/布局未完成）时不测量：0 尺寸会把内容层钉死在错误位置。
  if (base.width === 0 || base.height === 0) return;
  for (const g of terminals.visibleGroups) {
    const body = root.querySelector<HTMLElement>(`.ws-body[data-group-body="${g.id}"]`);
    if (!body) continue;
    const r = body.getBoundingClientRect();
    bodyGeom[g.id] = {
      left: `${r.left - base.left}px`,
      top: `${r.top - base.top}px`,
      width: `${r.width}px`,
      height: `${r.height}px`,
    };
  }
}

// 布局树（含分隔条比例）、标签组、页签归属/显示状态变化 → DOM 更新后重测。
watch(
  () => [
    terminals.workspaceLayout,
    terminals.groups.map((g) => `${g.id}:${g.activeTabId}`).join("|"),
    terminals.tabs.map((t) => `${t.id}:${t.groupId ?? ""}`).join("|"),
  ],
  () => recalc(),
  { deep: true, flush: "post" },
);

/** 分隔条拖拽：写回分支 ratio（store 响应式对象，deep watch 触发重测）。 */
function onRatio(node: SplitBranchNode, ratio: number) {
  node.ratio = ratio;
}

/** 页签当前是否显示：是所在标签组的当前页签。 */
function isShown(tab: TerminalTab): boolean {
  const g = tab.groupId ? groupById(tab.groupId) : undefined;
  return !!g && g.activeTabId === tab.id;
}

onMounted(() => {
  ro = new ResizeObserver(() => recalc());
  if (rootRef.value) ro.observe(rootRef.value);
  void nextTick(recalc);
  // 跨窗口拖拽：别的窗口的页签拖经本窗口时的落点高亮，以及松手后的接管。
  void track(
    listen<TabDragTargetPayload>(windowsApi.TAB_DRAG_TARGET_EVENT, (e) =>
      onExternalDragTarget(e.payload),
    ),
  );
  void track(
    listen<TabAdoptPayload>(windowsApi.TAB_ADOPT_EVENT, (e) => void onTabAdopt(e.payload)),
  );
  // 高亮来自外部事件：窗口重新获得焦点说明用户已经开始别的操作，清掉残留。
  window.addEventListener("focus", clearExternalDrag);
});
// 终端页被 KeepAlive 缓存：切回时 DOM 尺寸恢复，重新对齐一次内容层几何
// （隐藏期间 ResizeObserver 不触发，旧几何可能已失效）。
onActivated(() => {
  void nextTick(recalc);
});
onBeforeUnmount(() => {
  disposed = true;
  for (const un of unlistensBackend.splice(0)) un();
  window.removeEventListener("focus", clearExternalDrag);
  ro?.disconnect();
  ro = null;
  if (noticeTimer) clearTimeout(noticeTimer);
});

// --- 拖拽落点 ---------------------------------------------------------------

/** 正在拖拽的页签 id（显示操作提示）。 */
const dragTabKey = ref<string | null>(null);
/** 当前落点（拖动中实时更新）。 */
const dropTarget = ref<WorkspaceDropTarget | null>(null);

const dropHint = computed(() => {
  const t = dropTarget.value;
  if (!t || t.kind !== "body") return "";
  if (t.dir === "row") return t.before ? "松开：在左侧分屏显示" : "松开：在右侧分屏显示";
  return t.before ? "松开：在上方分屏显示" : "松开：在下方分屏显示";
});

function stripDropOf(groupId: string): number | null {
  const t = dropTarget.value;
  return t && t.kind === "strip" && t.groupId === groupId ? t.index : null;
}
function bodyDropOf(groupId: string): "left" | "right" | "top" | "bottom" | null {
  const t = dropTarget.value;
  if (!t || t.kind !== "body" || t.groupId !== groupId) return null;
  if (t.dir === "row") return t.before ? "left" : "right";
  return t.before ? "top" : "bottom";
}

/**
 * 按指针位置解析落点（client 坐标）。
 *
 * - 指针在某个标签条上 → 该条的第 N 个插入位置（按各标签中线判定，排除
 *   被拖的页签自己）；
 * - 指针在终端内容上 → 以该标签组内容区中心划分四象限，左右 = 并排分屏，
 *   上下 = 上下分屏。
 *
 * 命中的元素可能是内容层（.ws-tab，不在 .ws-group 里），所以内容区要经由
 * 页签所属标签组再查一次。
 */
function resolveDropTarget(x: number, y: number, sourceTabId: string): WorkspaceDropTarget | null {
  const el = document.elementFromPoint(x, y) as HTMLElement | null;
  if (!el) return null;
  const strip = el.closest<HTMLElement>("[data-group-strip]");
  if (strip?.dataset.groupStrip) {
    const els = Array.from(strip.querySelectorAll<HTMLElement>(".tab")).filter(
      (t) => t.dataset.tabKey !== sourceTabId,
    );
    let index = 0;
    for (const t of els) {
      const r = t.getBoundingClientRect();
      if (x > r.left + r.width / 2) index += 1;
      else break;
    }
    return { kind: "strip", groupId: strip.dataset.groupStrip, index };
  }
  const tabEl = el.closest<HTMLElement>(".ws-tab[data-tab-id]");
  const groupId = tabEl?.dataset.tabId
    ? (terminals.tabs.find((t) => t.id === tabEl.dataset.tabId)?.groupId ?? "")
    : (el.closest<HTMLElement>("[data-group-body]")?.dataset.groupBody ?? "");
  const body = groupId
    ? rootRef.value?.querySelector<HTMLElement>(`.ws-body[data-group-body="${groupId}"]`)
    : null;
  if (!body) return null;
  const r = body.getBoundingClientRect();
  if (r.width <= 0 || r.height <= 0) return null;
  const dx = (x - (r.left + r.width / 2)) / r.width;
  const dy = (y - (r.top + r.height / 2)) / r.height;
  const horizontal = Math.abs(dx) >= Math.abs(dy);
  return {
    kind: "body",
    groupId,
    dir: horizontal ? "row" : "col",
    before: horizontal ? dx < 0 : dy < 0,
  };
}

function onDragStart(key: string) {
  dragTabKey.value = key;
  dropTarget.value = null;
  notice.value = "";
}

function onDragEnd() {
  dragTabKey.value = null;
  dropTarget.value = null;
}

/** 指针落在来源页签自己所在的标签条上：只是组内排序，不画跨组插入线。 */
function isOwnStrip(target: WorkspaceDropTarget | null, sourceTabId: string): boolean {
  if (!target || target.kind !== "strip") return false;
  const source = terminals.tabs.find((t) => t.id === sourceTabId);
  return !!source && source.groupId === target.groupId;
}

/** 拖动中：指针在来源自己的标签条上时由 TabBar 画插入线，这里不重复。 */
function onDragMove(key: string, x: number, y: number, overOwnStrip: boolean) {
  if (overOwnStrip) {
    dropTarget.value = null;
    return;
  }
  const target = resolveDropTarget(x, y, key);
  dropTarget.value = isOwnStrip(target, key) ? null : target;
}

/**
 * 在标签条之外松手：按最终指针位置决定"并入某个标签条"还是"分屏显示"。
 * 指针不在任何面板上（落在工具栏/侧栏等）则取消，不做任何改动。
 */
function onContentDrop(key: string, x: number, y: number) {
  const target = resolveDropTarget(x, y, key);
  dropTarget.value = null;
  if (!target || isOwnStrip(target, key)) return;
  const source = terminals.tabs.find((t) => t.id === key);
  if (!source) return;
  if (target.kind === "strip") {
    if (terminals.moveTabToGroup(key, target.groupId, target.index)) emit("select", key);
    return;
  }
  // 把正在显示的页签往自己所在面板上拖：原组没有别的页签可接替，分屏后
  // 视觉上没有任何变化——直接提示，不做一次"看不见"的布局改写。
  if (target.groupId === source.groupId && terminals.groupTabs(target.groupId).length <= 1) {
    showNotice("把其它标签拖到这个终端区域，即可分屏同时显示");
    return;
  }
  // 落位后经 select 把焦点还给被移动的终端：拖拽起点在标签条（焦点停在标签
  // 元素上），而松手后浏览器补发的 click 已被 TabBar 吞掉，不会自己走到聚焦。
  if (terminals.splitWorkspaceTab(key, target.groupId, target.dir, target.before)) {
    emit("select", key);
  }
}

// --- 跨窗口拖拽（拖出成新窗口 / 并入本窗口） ----------------------------------

/** 另一个窗口的页签正拖到本窗口上方（落点高亮来自后端的 tab-drag:target）。 */
const externalDrag = ref(false);
/** 后端转发的拖拽事件的反订阅函数。 */
const unlistensBackend: UnlistenFn[] = [];
let disposed = false;
const track = (un: Promise<UnlistenFn>) =>
  un
    .then((fn) => {
      if (disposed) fn();
      else unlistensBackend.push(fn);
    })
    .catch((e) => console.error("订阅拖拽事件失败:", e));

/**
 * 页签能否离开本窗口。监控 / 文件树页签没有窗格，面板到新窗口后自建连接，
 * 随时可以搬。连接中/重连中/等待手动认证的终端页签不行：它们在等一个
 * 回调来写入实例 id，换窗口后那个回调找的还是本窗口的旧对象。ZMODEM 传输的
 * 状态机在终端组件里，同样搬不走。
 */
function canLeaveWindow(tab: TerminalTab): boolean {
  if (tab.kind !== "terminal") return true;
  if (tab.panes.some((p) => p.connecting || p.reconnecting)) return false;
  if (terminals.manualAuth?.tab === tab) return false;
  return !isTabBusy?.(tab);
}

/**
 * 标签条起始的横坐标：拖动的页签会成为新窗口的第一个页签，让指针仍落在它
 * 上面（后端按这个锚点摆放新窗口）。分屏时取最靠左的那条。
 */
function tabStripLeft(): number | null {
  let left: number | null = null;
  for (const el of rootRef.value?.querySelectorAll<HTMLElement>(".ws-strip .tabs-scroll") ?? []) {
    const r = el.getBoundingClientRect();
    if (r.width > 0) left = left === null ? r.left : Math.min(left, r.left);
  }
  return left;
}

/**
 * 页签在本窗口之外松手：拖到桌面上 = 新建窗口，拖到另一个窗口上 = 并入它。
 * 连接不变——目标窗口按窗格的实例 id 重新 attach。
 */
async function onOutsideDrop(key: string, hit: TabDropHit) {
  // 实际落回本窗口的非落点区域（工具栏/侧栏）：取消。
  if (hit.kind === "source") return;
  const tab = terminals.tabs.find((t) => t.id === key);
  if (!tab) return;
  if (!canLeaveWindow(tab)) {
    showNotice("页签正在连接或传输中，完成后再拖出窗口");
    return;
  }
  const snapshot = snapshotTab(tab);
  try {
    if (hit.kind === "window") {
      // 目标窗口确认接管后才在本地移除；它没接管（页面未就绪等）时页签留在原处。
      const accepted = await windowsApi.tabTransfer([snapshot], hit.label, hit.x, hit.y);
      if (!accepted) {
        showNotice("目标窗口暂时无法接收页签");
        return;
      }
    } else {
      // 锚点 = 标签条起点 + 页签内一段，纵向取页签中线（标题栏 36px + 页签条
      // 内边距 6px + 页签高 26px 的一半），与布局里的实际位置一致。
      await windowsApi.tabDetach(
        [snapshot],
        { x: (tabStripLeft() ?? 80) + 40, y: 55 },
        hit.screenX,
        hit.screenY,
      );
    }
    terminals.detachTab(tab);
  } catch (e) {
    console.error("移动页签到其它窗口失败:", e);
    showNotice("移动页签失败：" + String(e));
  }
}

/** 指针落在窗口里但不在任何落点上（侧栏/工具区）：当作放到焦点组标签条末尾。 */
function fallbackDropTarget(): WorkspaceDropTarget | null {
  const groupId = terminals.activeGroupId ?? terminals.visibleGroups[0]?.id;
  return groupId ? { kind: "strip", groupId, index: Number.MAX_SAFE_INTEGER } : null;
}

function clearExternalDrag() {
  if (!externalDrag.value) return;
  externalDrag.value = false;
  dropTarget.value = null;
}

/** 别的窗口的页签拖经本窗口：按窗口内拖拽同样的规则画落点。 */
function onExternalDragTarget(p: TabDragTargetPayload) {
  if (!p.active) {
    clearExternalDrag();
    return;
  }
  if (p.source === myLabel) return;
  externalDrag.value = true;
  // 被拖的页签不在本窗口，没有需要排除的键。
  dropTarget.value = resolveDropTarget(p.x, p.y, "") ?? fallbackDropTarget();
}

/**
 * 其它窗口把页签拖到了本窗口（后端转发）。接管成功后回 tabAdopted 确认，
 * 来源窗口收到确认才移除它那边的页签。
 */
async function onTabAdopt(p: TabAdoptPayload) {
  let adopted: TerminalTab[] = [];
  try {
    const target = resolveDropTarget(p.x, p.y, "") ?? fallbackDropTarget();
    if (target?.kind === "strip") {
      adopted = terminals.adoptTabs(p.tabs, {
        kind: "group",
        groupId: target.groupId,
        index: target.index,
      });
    } else if (target) {
      adopted = terminals.adoptTabs(p.tabs, {
        kind: "split",
        groupId: target.groupId,
        dir: target.dir,
        before: target.before,
      });
    }
  } catch (e) {
    console.error("接收其它窗口的页签失败:", e);
  }
  // 一个都没接管就不确认：来源窗口据此保留页签。
  if (adopted.length === 0) return;
  // 与窗口内拖拽一致：焦点交给拖来的页签——先把本窗口带到前台（松手不是点击，
  // 不会自己激活窗口），再由 select 把键盘焦点交给终端。
  void windowsApi.focusCurrentWindow().catch(() => {});
  emit("select", adopted[0].id);
  await windowsApi.tabAdopted(p.transferId).catch(() => {});
}

/**
 * 非阻塞提示（底部居中，pointer-events:none）。
 *
 * 不用 ElMessage：它固定在顶部中间，正好盖住标签条，3 秒内会挡住用户
 * 紧接着的点击/拖拽。
 */
const notice = ref("");
let noticeTimer: ReturnType<typeof setTimeout> | null = null;
function showNotice(text: string) {
  notice.value = text;
  if (noticeTimer) clearTimeout(noticeTimer);
  noticeTimer = setTimeout(() => {
    notice.value = "";
    noticeTimer = null;
  }, 2600);
}
</script>

<template>
  <div ref="rootRef" class="ws-split">
    <!-- 骨架 + 各标签组面板（标签条 + 内容区背景），面板随骨架直接布局 -->
    <SplitLayout :node="terminals.workspaceLayout" @ratio-change="onRatio">
      <template #leaf="{ leafId }">
        <div
          v-if="groupById(leafId)"
          class="ws-group"
          :class="{ 'is-split': isSplit, 'is-focused': leafId === terminals.activeGroupId }"
        >
          <div class="ws-strip" :data-group-strip="leafId">
            <TabBar
              :tabs="groupViews.items[leafId] ?? []"
              :active-key="groupViews.active[leafId]?.id ?? ''"
              :drop-index="stripDropOf(leafId)"
              :strip-active="stripDropOf(leafId) !== null"
              cross-window
              empty-hint="从左侧会话树双击连接，或拖入标签"
              @select="(k: string) => emit('select', k)"
              @close="(k: string) => emit('close', k)"
              @move="(from: string, to: string, before: boolean) => terminals.moveTab(from, to, before)"
              @command="(cmd: string, k: string) => emit('command', cmd, k)"
              @drag-start="onDragStart"
              @drag-move="onDragMove"
              @content-drop="onContentDrop"
              @outside-drop="onOutsideDrop"
              @drag-end="onDragEnd"
            />
            <div class="ws-tools">
              <button
                class="local-term-btn"
                title="打开本地终端（默认 Shell 可在设置中配置）"
                aria-label="打开本地终端"
                @click="emit('openLocal', leafId)"
              >
                <el-icon><Monitor /></el-icon>
              </button>
              <el-tooltip
                v-if="groupViews.active[leafId]?.disconnected"
                content="重连"
                placement="bottom"
              >
                <el-button
                  class="tool-btn"
                  link
                  :loading="groupViews.active[leafId]?.reconnecting"
                  @click="emit('reconnect', leafId)"
                >
                  <el-icon><Refresh /></el-icon>
                </el-button>
              </el-tooltip>
              <!-- 「更多」仅终端页签：分屏/清屏/字号对监控页签与空组没有对应动作 -->
              <el-dropdown
                v-if="groupViews.active[leafId]?.kind === 'terminal'"
                trigger="click"
                placement="bottom-end"
                @command="(cmd: string) => emit('more', cmd, leafId)"
              >
                <el-button class="tool-btn" link title="更多">
                  <el-icon><MoreFilled /></el-icon>
                </el-button>
                <template #dropdown>
                  <el-dropdown-menu>
                    <el-dropdown-item command="split-row" :icon="'Right'">
                      向右分屏 (Alt+Shift+=)
                    </el-dropdown-item>
                    <el-dropdown-item command="split-col" :icon="'Bottom'">
                      向下分屏 (Alt+Shift+-)
                    </el-dropdown-item>
                    <el-dropdown-item command="broadcast" :icon="'Bell'" divided>
                      {{ terminals.broadcastInput ? "关闭广播输入" : "广播输入" }} (Alt+Shift+B)
                    </el-dropdown-item>
                    <el-dropdown-item command="clear" :icon="'Delete'">清屏</el-dropdown-item>
                    <el-dropdown-item command="zoom-in" :icon="'ZoomIn'" divided>
                      字体增大 (Ctrl+=)
                    </el-dropdown-item>
                    <el-dropdown-item command="zoom-out" :icon="'ZoomOut'">
                      字体减小 (Ctrl+-)
                    </el-dropdown-item>
                  </el-dropdown-menu>
                </template>
              </el-dropdown>
            </div>
          </div>
          <div class="ws-body" :data-group-body="leafId">
            <div v-if="terminals.groupTabs(leafId).length === 0" class="ws-empty">
              <slot name="empty" />
            </div>
            <!-- 落点预览：半透明高亮将新建标签组的那一半 -->
            <div
              v-if="bodyDropOf(leafId)"
              class="ws-drop"
              :class="bodyDropOf(leafId)"
              aria-hidden="true"
            >
              <span class="ws-drop-pill">{{ dropHint }}</span>
            </div>
          </div>
        </div>
      </template>
    </SplitLayout>

    <!-- 内容承载层：所有页签平铺常驻，按所属标签组内容区的几何定位 -->
    <div class="ws-host">
      <div
        v-for="tab in terminals.tabs"
        v-show="isShown(tab)"
        :key="tab.id"
        class="ws-tab"
        :class="{ measuring: !(tab.groupId && bodyGeom[tab.groupId]) }"
        :data-tab-id="tab.id"
        :style="(tab.groupId && bodyGeom[tab.groupId]) || undefined"
        @mousedown="emit('tabMouseDown', tab.id)"
      >
        <slot name="tab" :tab="tab" />
      </div>
    </div>

    <!-- 拖拽操作提示 / 非阻塞提示（不拦截鼠标） -->
    <div v-if="dragTabKey || notice" class="ws-hint" aria-live="polite">
      <template v-if="dragTabKey">
        <el-icon><FullScreen /></el-icon>
        拖到终端区域：分屏显示 · 拖到标签条：移动标签 · 拖出窗口：新建窗口
      </template>
      <template v-else>{{ notice }}</template>
    </div>
  </div>
</template>

<style scoped lang="scss">
.ws-split {
  position: relative;
  width: 100%;
  height: 100%;
  min-width: 0;
  min-height: 0;
}
.ws-group {
  position: relative;
  display: flex;
  flex-direction: column;
  width: 100%;
  height: 100%;
  min-width: 0;
  min-height: 0;
  background: var(--el-bg-color);
}
/* 标签条：高度与原顶栏一致（38px），分屏后每个面板各一条 */
.ws-strip {
  display: flex;
  align-items: center;
  height: 38px;
  flex-shrink: 0;
  padding: 0 8px;
  background: var(--el-bg-color-overlay);
  border-bottom: 1px solid var(--el-border-color-lighter);
}
/* 多面板时：拥有焦点的面板标签条底部一条细线，提示快捷键/工具作用对象 */
.ws-group.is-split.is-focused .ws-strip {
  box-shadow: inset 0 -1px 0 var(--el-color-primary-light-5);
}
.ws-tools {
  display: flex;
  align-items: center;
  gap: 2px;
  flex-shrink: 0;
  margin-left: 4px;
}
.ws-body {
  position: relative;
  flex: 1;
  min-height: 0;
  min-width: 0;
}
.ws-empty {
  height: 100%;
}

/* 内容承载层：覆盖骨架但放行鼠标事件（面板自己的标签条/分隔条可点） */
.ws-host {
  position: absolute;
  inset: 0;
  pointer-events: none;
}
.ws-tab {
  position: absolute;
  min-width: 0;
  min-height: 0;
  pointer-events: auto;
}
/* 首帧几何未测量：先不占位（隐藏一帧），避免内容闪现在左上角 */
.ws-tab.measuring {
  visibility: hidden;
}

/* --- 落点预览 --- */
/* 内容区落点：虚线边界 + 半透明主色填充那一半，居中提示 */
.ws-drop {
  position: absolute;
  z-index: 40;
  inset: 0;
  display: flex;
  align-items: center;
  justify-content: center;
  pointer-events: none;
}
.ws-drop::before {
  content: "";
  position: absolute;
  width: 50%;
  height: 100%;
  border: 1px dashed var(--el-color-primary);
  border-radius: var(--app-radius-sm);
  background: var(--el-color-primary);
  opacity: 0.14;
}
.ws-drop.left::before {
  left: 4px;
}
.ws-drop.right::before {
  right: 4px;
}
.ws-drop.top::before,
.ws-drop.bottom::before {
  width: 100%;
  height: 50%;
}
.ws-drop.top::before {
  top: 4px;
}
.ws-drop.bottom::before {
  bottom: 4px;
}
.ws-drop-pill {
  position: relative;
  padding: 6px 12px;
  border: 1px solid var(--el-color-primary-light-5);
  border-radius: 999px;
  background: var(--el-bg-color-overlay);
  box-shadow: var(--app-shadow-2);
  color: var(--el-text-color-primary);
  font-size: 12px;
  white-space: nowrap;
}
/* 拖拽操作提示：底部居中 */
.ws-hint {
  position: absolute;
  left: 50%;
  bottom: 14px;
  z-index: 45;
  transform: translateX(-50%);
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 6px 14px;
  border: 1px solid var(--el-color-primary-light-5);
  border-radius: 999px;
  background: var(--el-bg-color-overlay);
  box-shadow: var(--app-shadow-2);
  color: var(--el-text-color-regular);
  font-size: 12px;
  white-space: nowrap;
  pointer-events: none;
}
.ws-hint .el-icon {
  color: var(--el-color-primary);
  font-size: 13px;
}

/* --- 面板工具（自 Workspace 顶栏迁入，每个面板一份） --- */
.local-term-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 26px;
  height: 26px;
  padding: 0;
  border: 1px solid var(--el-border-color-lighter);
  border-radius: var(--app-radius-sm);
  background: var(--el-fill-color-blank);
  color: var(--el-text-color-regular);
  font-size: 14px;
  cursor: pointer;
  flex-shrink: 0;
  transition: border-color 0.15s ease, color 0.15s ease, background-color 0.15s ease;
}
.local-term-btn:hover {
  border-color: var(--el-color-primary-light-5);
  color: var(--el-color-primary);
  background: var(--el-color-primary-light-9);
}
.tool-btn {
  padding: 5px;
  border-radius: var(--app-radius-sm);
  color: var(--el-text-color-secondary);
  transition: background-color 0.15s ease, color 0.15s ease;
}
.tool-btn:hover {
  color: var(--el-color-primary);
  background: var(--el-fill-color-light);
}
</style>
