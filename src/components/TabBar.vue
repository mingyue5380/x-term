<!--
  TabBar.vue — 共享标签栏组件

  从 Workspace（终端页）与 RemoteDesktopView（桌面页）的逐行雷同实现中抽取，
  统一以下交互与样式：
  - 点击切换 / 中键关闭 / 关闭按钮
  - Ctrl 序号提示（前 9 个 tab 显示序号）
  - 连接状态圆点（connecting 黄 / disconnected 红 / 正常绿）
  - 滚轮纵向转横向滚动
  - Pointer Events 标签拖拽（自绘跟随浮层）：标签栏内显示插入线并排序；
    拖到内容区时通过 dragStart/dragMove/contentDrop/dragEnd 事件由父级做分屏
  - 右键菜单（复制/复制 SSH 通道/重命名/断开连接/关闭/关闭其他/关闭全部/
    断开时显示重新连接），带视口钳制（窗口右/下边缘右键时菜单不会被裁掉）
    与统一 z-index。

  用法：
    <TabBar :tabs="items" :active-key="activeId" empty-hint="..."
            @select="..." @close="..." @move="..." @command="..." />
-->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref } from "vue";
import { useMenuKeyboard } from "@/composables/useMenuKeyboard";
import StatusDot from "@/components/StatusDot.vue";

/** 单个标签的数据抽象（终端 tab 与桌面 tab 的公共子集）。 */
export interface TabBarItem {
  /** 唯一键（调用方提供：终端页签用稳定 tab.id，桌面页签用其自身标识）。 */
  key: string;
  /** 标签标题。 */
  title: string;
  /** 可选的图标名（Element Plus 图标组件名，如 "DataLine"）；终端 tab 不传。 */
  icon?: string;
  /** 不显示连接状态圆点（无"连接状态"语义的页签，如服务器监控：它自建连接，
   *  状态由面板内容表达，圆点会误导为"一直正常"）。 */
  hideDot?: boolean;
  /** 连接中（黄点）。 */
  connecting?: boolean;
  /** 已断开（红点，右键菜单追加"重新连接"）。 */
  disconnected?: boolean;
  /** 是否可在右键菜单中"复制"（同配置新开一条独立连接；如 SSH 终端）。 */
  duplicable?: boolean;
  /** 是否可在右键菜单中"复制 SSH 通道"（同一条已认证连接上开新 channel，
   *  需已连接的 SSH——占位/断开的 tab 不显示）。 */
  cloneable?: boolean;
  /** 是否可在右键菜单中"重命名"（仅改本页签显示标题；终端页签启用，
   *  桌面页签暂不启用）。 */
  renamable?: boolean;
  /** 是否可在右键菜单中"断开连接"（保留页签与窗格，断开后可重连）。 */
  disconnectable?: boolean;
  /** 是否可在右键菜单中"连接"（存在已断开的终端窗格；覆盖层关闭后的
   *  统一重连入口）。桌面页签不设置，按 disconnected 显示"重新连接"。 */
  connectable?: boolean;
  /** 是否正在工作区分屏中同屏显示（非活动页签也可同时可见）。 */
  inSplit?: boolean;
}

const props = defineProps<{
  tabs: TabBarItem[];
  /** 当前激活的 tab key（store 的 activeTabId / activeId 可能为 null 表示无激活）。 */
  activeKey?: string | null;
  /** 无 tab 时的提示文案。 */
  emptyHint?: string;
  /**
   * 父级下发的插入位置（跨面板拖拽落到本标签条时）：插到第 N 个标签之前，
   * 等于 tabs.length 表示整条末尾；null = 无。本条自己发起的拖拽优先用内部状态。
   */
  dropIndex?: number | null;
  /** 父级标记本标签条为拖拽落点（高亮）。 */
  stripActive?: boolean;
}>();

const emit = defineEmits<{
  /** 点击切换 tab。 */
  select: [key: string];
  /** 关闭单个 tab（关闭按钮 / 中键）。 */
  close: [key: string];
  /** 拖拽排序：把 from 移到 target 的前/后。 */
  move: [from: string, to: string, before: boolean];
  /** 开始拖拽某个页签（Workspace 用于终端区域的分屏落点判定）。 */
  dragStart: [key: string];
  /** 拖拽中指针移动（client 坐标；overOwnStrip 表示在本标签条上排序）。 */
  dragMove: [key: string, x: number, y: number, overOwnStrip: boolean];
  /** 在标签条之外松手（终端页据此判断是否落入分屏区域）。 */
  contentDrop: [key: string, x: number, y: number];
  /** 拖拽结束/取消（清除分屏落点预览）。 */
  dragEnd: [];
  /** 右键菜单命令（作用于右键的 tab）。 */
  command: [
    cmd:
      | "duplicate"
      | "cloneChannel"
      | "rename"
      | "disconnect"
      | "close"
      | "closeOthers"
      | "closeAll"
      | "reconnect",
    key: string,
  ];
}>();

function onSelect(tab: TabBarItem) {
  emit("select", tab.key);
}

function onClose(tab: TabBarItem, e?: Event) {
  e?.stopPropagation();
  emit("close", tab.key);
}

function onAuxClick(tab: TabBarItem, e: MouseEvent) {
  // 中键关闭（并阻止中键自动滚动）。
  if (e.button === 1) {
    e.preventDefault();
    emit("close", tab.key);
  }
}

/** 标签区滚轮：纵向滚动转为横向滚动。 */
function onWheel(e: WheelEvent) {
  const el = e.currentTarget as HTMLElement;
  el.scrollLeft += e.deltaY;
}

// --- 拖拽（Pointer Events） --------------------------------------------------
// HTML5 DnD 在 Tauri/WebView2 下会被原生文件拖放干扰（拖拽影像不稳定、
// 光标可能变成"禁止"），这里与参考实现一致，改用 Pointer Events：
// - 自绘跟随指针的标签浮层；
// - 拖动经过标签条时显示插入位置、松手排序；
// - 拖动到标签条外时把坐标交给父级（终端页据此计算分屏落点）。

const dragKey = ref<string | null>(null);
/** 拖动经过本标签条时的插入位置：画在 beforeKey 标签左侧，或整条末尾。 */
const dropBeforeKey = ref<string | null>(null);
const dropAtEnd = ref(false);
const overStrip = ref(false);
const stripRef = ref<HTMLElement | null>(null);

/** 父级下发的外部插入线（仅非本条发起的拖拽生效；本条拖拽用内部状态）。 */
const externalBeforeKey = computed(() => {
  if (overStrip.value || props.dropIndex == null || props.dropIndex < 0) return null;
  if (props.dropIndex >= props.tabs.length) return null;
  return props.tabs[props.dropIndex]?.key ?? null;
});
const externalAtEnd = computed(
  () => !overStrip.value && props.dropIndex != null && props.dropIndex >= props.tabs.length,
);

/**
 * 拖拽松手后浏览器仍会补发一次 click：指针捕获让按下/抬起落在同一个元素，
 * click 的目标就是被拖的标签——不拦掉的话每次拖完都会把它误切换为活动标签
 * （Esc 取消拖拽后也一样）。用一次性标记在捕获阶段吞掉；用户下一次真实按下
 * 会复位标记，不会吞掉正常点击。
 */
let swallowNextClick = false;
function onStripClickCapture(e: MouseEvent) {
  if (!swallowNextClick) return;
  swallowNextClick = false;
  e.stopPropagation();
  e.preventDefault();
}

interface PointerDragState {
  key: string;
  startX: number;
  startY: number;
  active: boolean;
}

interface StripDropTarget {
  over: boolean;
  beforeKey: string | null;
  atEnd: boolean;
  lastKey: string | null;
}

let dragPointer: PointerDragState | null = null;
/** 跟随指针的标签浮层（body 下 fixed 定位，pointer-events:none）。 */
let ghostEl: HTMLElement | null = null;

/** 克隆当前标签作为拖拽浮层（去掉关闭按钮，保留标题/序号/状态点）。 */
function makeDragGhost(key: string): HTMLElement | null {
  const el = Array.from(stripRef.value?.querySelectorAll<HTMLElement>(".tab") ?? []).find(
    (t) => t.dataset.tabKey === key,
  );
  if (!el) return null;
  const rect = el.getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return null;
  const ghost = el.cloneNode(true) as HTMLElement;
  ghost.classList.remove("dragging");
  ghost.classList.add("tab-drag-ghost");
  ghost.querySelector(".close")?.remove();
  ghost.style.position = "fixed";
  ghost.style.left = "0";
  ghost.style.top = "0";
  ghost.style.width = `${rect.width}px`;
  ghost.style.height = `${rect.height}px`;
  ghost.style.boxSizing = "border-box";
  ghost.style.margin = "0";
  ghost.style.pointerEvents = "none";
  ghost.style.willChange = "transform";
  ghost.setAttribute("aria-hidden", "true");
  document.body.appendChild(ghost);
  return ghost;
}

function positionGhost(x: number, y: number) {
  if (!ghostEl) return;
  ghostEl.style.transform = `translate3d(${x + 14}px, ${y + 12}px, 0)`;
}

/** 指针是否在本标签条上；是则计算插入位置（排除拖拽源）。 */
function resolveStripTarget(x: number, y: number, sourceKey: string): StripDropTarget {
  const strip = stripRef.value;
  const el = document.elementFromPoint(x, y) as HTMLElement | null;
  if (!strip || !el || !strip.contains(el)) {
    return { over: false, beforeKey: null, atEnd: false, lastKey: null };
  }
  const others = Array.from(strip.querySelectorAll<HTMLElement>(".tab")).filter(
    (t) => t.dataset.tabKey !== sourceKey,
  );
  let index = 0;
  for (const t of others) {
    const r = t.getBoundingClientRect();
    if (x > r.left + r.width / 2) index += 1;
    else break;
  }
  return {
    over: true,
    beforeKey: others[index]?.dataset.tabKey ?? null,
    atEnd: index >= others.length,
    lastKey: others[others.length - 1]?.dataset.tabKey ?? null,
  };
}

function clearStripDrop() {
  dropBeforeKey.value = null;
  dropAtEnd.value = false;
  overStrip.value = false;
}

function cleanupDrag() {
  const notified = dragKey.value !== null;
  ghostEl?.remove();
  ghostEl = null;
  document.body.classList.remove("tab-dragging");
  dragPointer = null;
  dragKey.value = null;
  clearStripDrop();
  // 只在真正进入过拖拽时通知（普通点击不发 dragStart/dragEnd）。
  if (notified) {
    swallowNextClick = true;
    emit("dragEnd");
  }
}

function abortDrag() {
  if (!dragPointer) return;
  cleanupDrag();
}

function onTabPointerDown(e: PointerEvent, tab: TabBarItem) {
  if (e.button !== 0) return;
  // 新的一次真实按下：之前若没有补发 click（例如排序后浏览器不再派发），
  // 标记要在这里复位，避免吞掉用户的下一次正常点击。
  swallowNextClick = false;
  // 关闭按钮按下不启动拖拽（点击关闭照常）。
  if ((e.target as HTMLElement).closest(".close")) return;
  // 打开中的右键菜单先收起，避免拖拽落点被菜单遮挡/误判。
  closeMenu();
  // 捕获指针：拖出标签条甚至窗口仍能收到 move/up；失败时靠 window 监听兜底。
  try {
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
  } catch {
    /* 个别环境不支持指针捕获 */
  }
  dragPointer = {
    key: tab.key,
    startX: e.clientX,
    startY: e.clientY,
    active: false,
  };
}

function onWindowPointerMove(e: PointerEvent) {
  const d = dragPointer;
  if (!d) return;
  if (!d.active) {
    const dx = e.clientX - d.startX;
    const dy = e.clientY - d.startY;
    // 移动 5px 后才进入拖拽，保留普通点击。
    if (dx * dx + dy * dy < 25) return;
    d.active = true;
    dragKey.value = d.key;
    ghostEl = makeDragGhost(d.key);
    positionGhost(e.clientX, e.clientY);
    document.body.classList.add("tab-dragging");
    emit("dragStart", d.key);
  }
  e.preventDefault();
  positionGhost(e.clientX, e.clientY);
  const t = resolveStripTarget(e.clientX, e.clientY, d.key);
  overStrip.value = t.over;
  dropBeforeKey.value = t.beforeKey;
  dropAtEnd.value = t.atEnd;
  emit("dragMove", d.key, e.clientX, e.clientY, t.over);
}

function finishPointerDrag(e: PointerEvent, dropped: boolean) {
  const d = dragPointer;
  if (!d) return;
  const active = d.active;
  const target = active ? resolveStripTarget(e.clientX, e.clientY, d.key) : null;
  try {
    if (active && dropped) {
      if (target?.over) {
        // 标签条内：排序（插到 beforeKey 之前，或整条末尾）。
        if (target.beforeKey) emit("move", d.key, target.beforeKey, true);
        else if (target.lastKey) emit("move", d.key, target.lastKey, false);
      } else {
        // 标签条外：交给终端页判断是否落入分屏区域并执行移动。
        emit("contentDrop", d.key, e.clientX, e.clientY);
      }
    }
  } finally {
    // 无论父级处理是否抛错，都清理浮层/光标/拖拽状态。
    cleanupDrag();
  }
}

function onWindowPointerUp(e: PointerEvent) {
  if (!dragPointer) return;
  finishPointerDrag(e, true);
}

function onWindowPointerCancel() {
  abortDrag();
}

function onWindowBlur() {
  abortDrag();
}

/** Esc 取消拖拽（捕获阶段，优先于终端/菜单的 Esc 处理）。 */
function onDragKeydown(e: KeyboardEvent) {
  if (e.key !== "Escape" || !dragPointer) return;
  e.preventDefault();
  abortDrag();
}

// --- 右键菜单（视口钳制 + 统一 z-index） -------------------------------------

/** 菜单浮层的估算尺寸（钳制坐标用，需覆盖最坏情况：复制通道 + 复制 +
 *  重命名 + 4 项 + 2 分隔线）。 */
const MENU_W = 150;
const MENU_H = 270;

const menu = ref<{ x: number; y: number; tab: TabBarItem | null }>({
  x: 0,
  y: 0,
  tab: null,
});
/** 右键菜单根元素（键盘导航用）。 */
const menuEl = ref<HTMLElement | null>(null);

function onContextMenu(tab: TabBarItem, e: MouseEvent) {
  // 窗口右/下边缘右键时按菜单估算尺寸钳制坐标，避免菜单超出视口被裁掉。
  menu.value = {
    x: Math.min(e.clientX, window.innerWidth - MENU_W - 8),
    y: Math.min(e.clientY, window.innerHeight - MENU_H - 8),
    tab,
  };
  void focusFirst();
}

function closeMenu() {
  menu.value.tab = null;
}

const { focusFirst, onKeydown: onMenuKeydown, onItemKeydown } = useMenuKeyboard(
  menuEl,
  closeMenu,
);

function onMenuCommand(
  cmd:
    | "duplicate"
    | "cloneChannel"
    | "rename"
    | "disconnect"
    | "close"
    | "closeOthers"
    | "closeAll"
    | "reconnect"
) {
  const t = menu.value.tab;
  closeMenu();
  if (t) emit("command", cmd, t.key);
}

// 点击任意处 / Esc 关闭菜单（挂 window，随组件生命周期注销）。
function onWindowClick() {
  closeMenu();
}
function onWindowKeydown(e: KeyboardEvent) {
  if (e.key === "Escape") closeMenu();
}
onMounted(() => {
  window.addEventListener("click", onWindowClick);
  window.addEventListener("keydown", onWindowKeydown);
  window.addEventListener("keydown", onDragKeydown, true);
  // passive:false：拖拽中 preventDefault，避免拖过文本/输入框时选中文本。
  window.addEventListener("pointermove", onWindowPointerMove, { passive: false });
  window.addEventListener("pointerup", onWindowPointerUp);
  window.addEventListener("pointercancel", onWindowPointerCancel);
  window.addEventListener("blur", onWindowBlur);
});
onBeforeUnmount(() => {
  window.removeEventListener("click", onWindowClick);
  window.removeEventListener("keydown", onWindowKeydown);
  window.removeEventListener("keydown", onDragKeydown, true);
  window.removeEventListener("pointermove", onWindowPointerMove);
  window.removeEventListener("pointerup", onWindowPointerUp);
  window.removeEventListener("pointercancel", onWindowPointerCancel);
  window.removeEventListener("blur", onWindowBlur);
  // 拖拽中组件被卸载（切页/关窗）：清理浮层与 body 光标类。
  dragPointer = null;
  ghostEl?.remove();
  ghostEl = null;
  dragKey.value = null;
  clearStripDrop();
  document.body.classList.remove("tab-dragging");
});

defineExpose({ closeMenu });
</script>

<template>
  <div
    ref="stripRef"
    class="tabs-scroll"
    role="tablist"
    :class="{ 'drop-active': overStrip || props.stripActive }"
    @wheel="onWheel"
    @click.capture="onStripClickCapture"
  >
    <div
      v-for="(tab, i) in props.tabs"
      :key="tab.key"
      class="tab"
      :class="{
        active: tab.key === props.activeKey,
        dragging: dragKey === tab.key,
        'in-split': tab.inSplit && tab.key !== props.activeKey,
        'drop-before':
          overStrip ? dropBeforeKey === tab.key : externalBeforeKey === tab.key,
        'drop-after':
          (overStrip && dropAtEnd && i === props.tabs.length - 1) ||
          (externalAtEnd && i === props.tabs.length - 1),
      }"
      :data-tab-key="tab.key"
      role="tab"
      :aria-selected="tab.key === props.activeKey"
      tabindex="0"
      :title="tab.title"
      @click="onSelect(tab)"
      @keydown.enter.prevent="onSelect(tab)"
      @keydown.space.prevent="onSelect(tab)"
      @auxclick="(e: MouseEvent) => onAuxClick(tab, e)"
      @mousedown.middle.prevent
      @contextmenu.prevent="(e: MouseEvent) => onContextMenu(tab, e)"
      @pointerdown="(e: PointerEvent) => onTabPointerDown(e, tab)"
    >
      <StatusDot
        v-if="!tab.hideDot"
        :tone="tab.disconnected ? 'danger' : tab.connecting ? 'warning' : 'success'"
        :size="7"
        :pulse="!!tab.connecting"
      />
      <el-icon v-if="tab.icon" class="tab-ico"><component :is="tab.icon" /></el-icon>
      <span v-if="i < 9" class="tab-idx">{{ i + 1 }}</span>
      <span class="title">{{ tab.title }}</span>
      <el-icon class="close" @click="(e: Event) => onClose(tab, e)"><Close /></el-icon>
    </div>
    <div v-if="props.tabs.length === 0 && props.emptyHint" class="tab-hint">
      {{ props.emptyHint }}
    </div>

    <!-- 右键菜单（fixed 浮层） -->
    <div
      v-if="menu.tab"
      ref="menuEl"
      class="tab-menu"
      role="menu"
      tabindex="-1"
      :style="{ left: menu.x + 'px', top: menu.y + 'px' }"
      @keydown="onMenuKeydown"
      @click.stop
    >
      <!-- 复制 SSH 通道：同一条已认证连接上开新 channel（不重新认证） -->
      <div
        v-if="menu.tab?.cloneable"
        class="tab-menu-item"
        role="menuitem"
        tabindex="-1"
        title="在同一条已认证连接上开新终端标签页，不重新认证（二次认证无需再输口令码）"
        @keydown="onItemKeydown"
        @click="onMenuCommand('cloneChannel')"
      >
        复制 SSH 通道
      </div>
      <!-- 复制：同配置新开一条独立连接 -->
      <div
        v-if="menu.tab?.duplicable"
        class="tab-menu-item"
        role="menuitem"
        tabindex="-1"
        title="用同一会话配置新开一条独立连接的终端标签页（会重新认证）"
        @keydown="onItemKeydown"
        @click="onMenuCommand('duplicate')"
      >
        复制
      </div>
      <!-- 重命名：仅改本页签显示标题（不回写会话配置） -->
      <div
        v-if="menu.tab?.renamable"
        class="tab-menu-item"
        role="menuitem"
        tabindex="-1"
        title="修改本页签显示的标题（不影响会话配置名称）"
        @keydown="onItemKeydown"
        @click="onMenuCommand('rename')"
      >
        重命名
      </div>
      <div class="tab-menu-sep" v-if="menu.tab?.duplicable || menu.tab?.renamable" />
      <!-- 连接状态操作：同一位置按状态显示——已连接时「断开连接」，
           已断开（覆盖层可手动关闭）时「连接」；混合页签两者都显示 -->
      <template v-if="menu.tab?.disconnectable">
        <div
          class="tab-menu-item"
          role="menuitem"
          tabindex="-1"
          title="断开当前页签的全部终端连接（页签保留，可重新连接）"
          @keydown="onItemKeydown"
          @click="onMenuCommand('disconnect')"
        >
          断开连接
        </div>
      </template>
      <template v-if="menu.tab?.connectable">
        <div
          class="tab-menu-item"
          role="menuitem"
          tabindex="-1"
          title="连接该页签内所有已断开的窗格"
          @keydown="onItemKeydown"
          @click="onMenuCommand('reconnect')"
        >
          连接
        </div>
      </template>
      <div
        class="tab-menu-sep"
        v-if="menu.tab?.disconnectable || menu.tab?.connectable"
      />
      <div
        class="tab-menu-item"
        role="menuitem"
        tabindex="-1"
        @keydown="onItemKeydown"
        @click="onMenuCommand('close')"
      >
        关闭
      </div>
      <div
        class="tab-menu-item"
        role="menuitem"
        tabindex="-1"
        @keydown="onItemKeydown"
        @click="onMenuCommand('closeOthers')"
      >
        关闭其他
      </div>
      <div
        class="tab-menu-item"
        role="menuitem"
        tabindex="-1"
        @keydown="onItemKeydown"
        @click="onMenuCommand('closeAll')"
      >
        关闭全部
      </div>
      <!-- 桌面页签：没有 connectable 语义，保留原有底部「重新连接」入口 -->
      <template v-if="menu.tab?.disconnected && menu.tab?.connectable === undefined">
        <div class="tab-menu-sep" />
        <div
          class="tab-menu-item"
          role="menuitem"
          tabindex="-1"
          title="重新连接该终端"
          @keydown="onItemKeydown"
          @click="onMenuCommand('reconnect')"
        >
          重新连接
        </div>
      </template>
    </div>
  </div>
</template>

<style scoped lang="scss">
.tabs-scroll {
  display: flex;
  align-items: center;
  flex: 1;
  min-width: 0;
  overflow-x: auto;
  /* 页签多时用悬停渐显的细滚动条提示可横滑，平时不占视觉 */
  scrollbar-width: thin;
}
.tabs-scroll::-webkit-scrollbar {
  height: 3px;
}
.tabs-scroll::-webkit-scrollbar-thumb {
  background: transparent;
  border-radius: 2px;
  transition: background 0.15s ease;
}
.tabs-scroll:hover::-webkit-scrollbar-thumb {
  background: var(--el-border-color);
}
.tabs-scroll::-webkit-scrollbar-track {
  background: transparent;
}
.tab {
  position: relative;
  display: flex;
  align-items: center;
  gap: 7px;
  height: 26px;
  padding: 0 10px;
  margin-right: 4px;
  border-radius: var(--app-radius-sm);
  cursor: pointer;
  font-size: 12px;
  color: var(--el-text-color-secondary);
  max-width: 200px;
  user-select: none;
  transition: background-color 0.15s ease, color 0.15s ease;
}
.tab:hover {
  background: var(--el-fill-color-light);
  color: var(--el-text-color-primary);
}
/* 键盘焦点：页签可聚焦（Enter/空格切换），内描边避免改变布局 */
.tab:focus-visible {
  outline: 2px solid var(--el-color-primary);
  outline-offset: -2px;
}
.tab.active {
  background: var(--el-color-primary-light-9);
  color: var(--el-color-primary);
  font-weight: 500;
}
/* 激活 tab 顶部高光线 */
.tab.active::after {
  content: "";
  position: absolute;
  top: 0;
  left: 10px;
  right: 10px;
  height: 2px;
  border-radius: 0 0 2px 2px;
  background: var(--el-color-primary);
}
.tab .title {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
/* 可选图标（如监控页签的 DataLine），与状态圆点并列 */
.tab .tab-ico {
  font-size: 12px;
  flex-shrink: 0;
}
/* 拖拽中的 tab 半透明提示（源位置） */
.tab.dragging {
  opacity: 0.4;
}
/* 分屏中可见但非活动的页签：底部细线提示它正显示在另一个分屏面板 */
.tab.in-split {
  box-shadow: inset 0 -2px 0 var(--el-color-primary-light-5);
}
/* 拖动经过标签条：整条轻微高亮，提示松手可排序 */
.tabs-scroll.drop-active {
  border-radius: var(--app-radius-sm);
  background: var(--el-color-primary-light-9);
}
/* 插入位置指示线（beforeKey 左侧 / 整条末尾） */
.tab.drop-before::before,
.tab.drop-after::before {
  content: "";
  position: absolute;
  top: 4px;
  bottom: 4px;
  width: 2px;
  border-radius: 2px;
  background: var(--el-color-primary);
  box-shadow: 0 0 8px var(--el-color-primary-light-5);
}
.tab.drop-before::before {
  left: 0;
}
.tab.drop-after::before {
  right: 0;
}
/* 跟随指针的标签浮层：DOM 克隆 + transform 跟随，不依赖浏览器 drag image */
.tab-drag-ghost {
  position: fixed;
  top: 0;
  left: 0;
  background: var(--el-bg-color-overlay) !important;
  border: 1px solid var(--el-color-primary-light-5);
  border-radius: var(--app-radius-sm);
  box-shadow: 0 10px 26px rgba(0, 0, 0, 0.28);
  color: var(--el-text-color-primary);
  opacity: 1 !important;
  pointer-events: none;
  will-change: transform;
  z-index: 9999;
}
/* 源标签的激活顶部高光线不在浮层里显示 */
.tab-drag-ghost::after {
  display: none;
}
/* 拖拽期间统一抓取光标，避免经过不可放置区域时出现"禁止"标志 */
:global(body.tab-dragging),
:global(body.tab-dragging *) {
  cursor: grabbing !important;
  user-select: none;
  -webkit-user-select: none;
}
/* 关闭按钮：悬浮/激活时才显示（Chrome/VS Code 惯例），悬停红色警示 */
.tab .close {
  font-size: 12px;
  padding: 2px;
  border-radius: var(--app-radius-xs);
  color: var(--el-text-color-placeholder);
  opacity: 0;
  transition:
    opacity 0.15s ease,
    background-color 0.15s ease,
    color 0.15s ease;
}
.tab:hover .close,
.tab.active .close {
  opacity: 1;
}
.tab .close:hover {
  background: var(--el-color-danger-light-9);
  color: var(--el-color-danger);
}
/* Ctrl 序号：等宽小徽标 */
.tab-idx {
  min-width: 15px;
  height: 15px;
  line-height: 15px;
  padding: 0 3px;
  border-radius: var(--app-radius-xs);
  background: var(--el-fill-color-dark);
  color: var(--el-text-color-placeholder);
  font-family: var(--app-font-mono);
  font-size: 10px;
  text-align: center;
  flex-shrink: 0;
  margin-right: 1px;
}
.tab.active .tab-idx {
  background: var(--el-color-primary-light-8);
  color: var(--el-color-primary);
}
.tab-hint {
  font-size: 12px;
  color: var(--el-text-color-secondary);
  margin-left: 8px;
}

/* --- Tab 右键菜单（fixed 浮层） --- */
.tab-menu {
  position: fixed;
  min-width: 148px;
  background: var(--el-bg-color-overlay);
  border: 1px solid var(--el-border-color-lighter);
  border-radius: var(--app-radius-md);
  box-shadow: var(--app-shadow-2);
  padding: 4px;
  /* 统一浮层层级（与 SqlConsoleView 菜单一致；高于 el-dialog 遮罩 2000+，
     低于右侧终端右键菜单被浮层遮挡的问题不复存在）。 */
  z-index: 3000;
}
.tab-menu-item {
  padding: 6px 10px;
  border-radius: var(--app-radius-xs);
  font-size: 13px;
  color: var(--el-text-color-primary);
  cursor: pointer;
  transition: background-color 0.12s ease, color 0.12s ease;
}
.tab-menu-item:hover {
  background: var(--el-color-primary-light-9);
  color: var(--el-color-primary);
}
.tab-menu-sep {
  height: 1px;
  background: var(--el-border-color-lighter);
  margin: 4px 6px;
}
</style>
