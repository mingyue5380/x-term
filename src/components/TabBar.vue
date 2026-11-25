<!--
  TabBar.vue — 共享标签栏组件

  从 Workspace（终端页）与 RemoteDesktopView（桌面页）的逐行雷同实现中抽取，
  统一以下交互与样式：
  - 点击切换 / 中键关闭 / 关闭按钮
  - Ctrl 序号提示（前 9 个 tab 显示序号）
  - 连接状态圆点（connecting 黄 / disconnected 红 / 正常绿）
  - 滚轮纵向转横向滚动
  - HTML5 拖拽排序（过半即换位，通过 move 事件交给 store 执行）；
    dragStart/dragEnd 事件供终端页把页签拖到内容区做分屏
  - 右键菜单（复制/复制 SSH 通道/重命名/断开连接/关闭/关闭其他/关闭全部/
    断开时显示重新连接），带视口钳制（窗口右/下边缘右键时菜单不会被裁掉）
    与统一 z-index。

  用法：
    <TabBar :tabs="items" :active-key="activeId" empty-hint="..."
            @select="..." @close="..." @move="..." @command="..." />
-->
<script setup lang="ts">
import { onBeforeUnmount, onMounted, ref } from "vue";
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
}

const props = defineProps<{
  tabs: TabBarItem[];
  /** 当前激活的 tab key（store 的 activeTabId / activeId 可能为 null 表示无激活）。 */
  activeKey?: string | null;
  /** 无 tab 时的提示文案。 */
  emptyHint?: string;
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

// --- 拖拽排序（HTML5 DnD，dragover 时按过半即换位） -------------------------

const dragKey = ref<string | null>(null);

function onDragStart(e: DragEvent, key: string) {
  dragKey.value = key;
  emit("dragStart", key);
  if (e.dataTransfer) {
    e.dataTransfer.effectAllowed = "move";
    // 自定义类型供终端内容区识别"页签拖拽"（dragover 阶段读不到数据，
    // 内容区主要靠 dragStart 事件同步的 key 判断，这里是 drop 兜底）。
    try {
      e.dataTransfer.setData("application/x-x-term-tab", key);
    } catch {
      /* 个别 webview 拒绝自定义 MIME：不影响排序与 dragStart 同步的 key */
    }
    e.dataTransfer.setData("text/plain", key);
  }
}

function onDragOver(e: DragEvent, targetKey: string) {
  const from = dragKey.value;
  if (!from || from === targetKey) return;
  e.preventDefault();
  if (e.dataTransfer) e.dataTransfer.dropEffect = "move";
  const el = e.currentTarget as HTMLElement;
  // offsetX 相对 e.target（tab 内的 dot/标题等子元素，各自左缘重新计数），
  // 与整个 tab 的宽度比会判错方向；统一换算到 tab 自身的坐标空间。
  const rect = el.getBoundingClientRect();
  const before = e.clientX - rect.left < rect.width / 2;
  emit("move", from, targetKey, before);
}

function onDragEnd() {
  dragKey.value = null;
  emit("dragEnd");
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
});
onBeforeUnmount(() => {
  window.removeEventListener("click", onWindowClick);
  window.removeEventListener("keydown", onWindowKeydown);
});

defineExpose({ closeMenu });
</script>

<template>
  <div class="tabs-scroll" role="tablist" @wheel="onWheel">
    <div
      v-for="(tab, i) in props.tabs"
      :key="tab.key"
      class="tab"
      :class="{ active: tab.key === props.activeKey, dragging: dragKey === tab.key }"
      role="tab"
      :aria-selected="tab.key === props.activeKey"
      tabindex="0"
      draggable="true"
      :title="tab.title"
      @click="onSelect(tab)"
      @keydown.enter.prevent="onSelect(tab)"
      @keydown.space.prevent="onSelect(tab)"
      @auxclick="(e: MouseEvent) => onAuxClick(tab, e)"
      @mousedown.middle.prevent
      @contextmenu.prevent="(e: MouseEvent) => onContextMenu(tab, e)"
      @dragstart="(e: DragEvent) => onDragStart(e, tab.key)"
      @dragover="(e: DragEvent) => onDragOver(e, tab.key)"
      @dragend="onDragEnd"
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
/* 拖拽中的 tab 半透明提示 */
.tab.dragging {
  opacity: 0.5;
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
