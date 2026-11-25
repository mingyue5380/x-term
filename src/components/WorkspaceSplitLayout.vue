<script setup lang="ts">
/**
 * 工作区分屏骨架 + 多页签同屏层。
 *
 * 与 SplitArea（页签内窗格）同一套思路：
 * - SplitLayout 只渲染布局几何（叶子 = 空盒子，data-split-leaf = 页签 id）；
 * - 所有页签内容按 tab.id **平铺常驻挂载**，绝对定位到骨架叶子几何上；
 *   不在布局中的页签 display:none 隐藏但保持挂载（终端/监控继续运行）。
 *
 * 分屏（可见叶子 > 1）时每个面板顶部显示一条页签头：标题 + 移出分屏按钮。
 * 移出只改变工作区布局，不关闭终端；关闭终端仍走标签栏的关闭流程。
 */
import {
  computed,
  nextTick,
  onActivated,
  onBeforeUnmount,
  onMounted,
  reactive,
  ref,
  watch,
} from "vue";
import type { SplitBranchNode, SplitNode } from "@/utils/splitLayout";
import { collectLeafIds } from "@/utils/splitLayout";
import SplitLayout from "@/components/SplitLayout.vue";
import type { TerminalTab } from "@/stores/terminals";

const props = defineProps<{
  layout: SplitNode;
  tabs: TerminalTab[];
  activeTabId: string | null;
}>();

const emit = defineEmits<{
  /** 点击面板头/激活面板。 */
  (e: "activate", tabId: string): void;
  /** 从分屏移出（不关闭终端）。 */
  (e: "remove", tabId: string): void;
}>();

defineSlots<{
  tab(props: { tab: TerminalTab }): unknown;
}>();

const rootRef = ref<HTMLElement | null>(null);
/** 可见页签 id（布局顺序）。 */
const visibleIds = computed(() => collectLeafIds(props.layout));
const isSplit = computed(() => visibleIds.value.length > 1);

/** 每个面板相对根容器的几何（px 字符串）。 */
const geom = reactive<Record<string, { left: string; top: string; width: string; height: string }>>({});
let ro: ResizeObserver | null = null;

/** 读取骨架盒子 rect，同步到可见页签面板。 */
function recalc() {
  const root = rootRef.value;
  if (!root) return;
  const base = root.getBoundingClientRect();
  for (const id of visibleIds.value) {
    if (!id) continue;
    const box = root.querySelector(`.split-leaf[data-split-leaf="${id}"]`);
    if (!box) continue;
    const r = box.getBoundingClientRect();
    geom[id] = {
      left: `${r.left - base.left}px`,
      top: `${r.top - base.top}px`,
      width: `${r.width}px`,
      height: `${r.height}px`,
    };
  }
}

// 布局树结构/比例、页签增删 → DOM 更新后重算几何（flush:post 确保骨架先渲染）。
watch(
  () => [props.layout, props.tabs.length],
  () => recalc(),
  { deep: true, flush: "post" },
);

/** 分隔条拖拽：直接写回分支 ratio（store 响应式对象，deep watch 触发重算）。 */
function onRatio(node: SplitBranchNode, ratio: number) {
  node.ratio = ratio;
}

onMounted(() => {
  ro = new ResizeObserver(() => recalc());
  if (rootRef.value) ro.observe(rootRef.value);
  void nextTick(recalc);
});
// 终端页被 KeepAlive 缓存：切走再切回时 DOM 尺寸恢复，重新对齐一次面板几何
// （隐藏期间 ResizeObserver 可能把几何算成 0）。
onActivated(() => {
  void nextTick(recalc);
});
onBeforeUnmount(() => {
  ro?.disconnect();
  ro = null;
});
</script>

<template>
  <div ref="rootRef" class="ws-split">
    <SplitLayout :node="layout" @ratio-change="onRatio" />
    <div class="ws-host">
      <div
        v-for="tab in tabs"
        v-show="visibleIds.includes(tab.id)"
        :key="tab.id"
        class="ws-pane"
        :class="{ active: tab.id === activeTabId, 'with-head': isSplit, measuring: !geom[tab.id] }"
        :data-tab-id="tab.id"
        :style="geom[tab.id]"
        @mousedown="emit('activate', tab.id)"
      >
        <div v-if="isSplit" class="ws-pane-head">
          <span class="ws-pane-title" :title="tab.displayTitle">{{ tab.displayTitle }}</span>
          <span class="ws-pane-spacer" />
          <button
            class="ws-pane-remove"
            title="从分屏移出（不关闭终端）"
            aria-label="从分屏移出"
            @mousedown.stop
            @click.stop="emit('remove', tab.id)"
          >
            <el-icon><Minus /></el-icon>
          </button>
        </div>
        <div class="ws-pane-body">
          <slot name="tab" :tab="tab" />
        </div>
      </div>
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
/* 面板承载层：覆盖骨架但放行鼠标事件（分隔条拖拽在骨架上） */
.ws-host {
  position: absolute;
  inset: 0;
  pointer-events: none;
}
.ws-pane {
  position: absolute;
  display: flex;
  flex-direction: column;
  min-width: 0;
  min-height: 0;
  overflow: hidden;
  pointer-events: auto;
  background: var(--el-bg-color);
}
/* 首帧几何未测量：先铺满，避免闪现在左上角 */
.ws-pane.measuring {
  inset: 0;
}
/* 分屏时活动面板高亮（outline 不占布局空间） */
.ws-pane.with-head.active {
  outline: 1px solid var(--el-color-primary);
  outline-offset: -1px;
  z-index: 1;
}
/* 面板头：分屏时才显示，用于识别与移出分屏 */
.ws-pane-head {
  display: flex;
  align-items: center;
  gap: 4px;
  height: 26px;
  padding: 0 6px;
  flex-shrink: 0;
  background: var(--el-fill-color-light);
  border-bottom: 1px solid var(--el-border-color-lighter);
  user-select: none;
}
.ws-pane-title {
  min-width: 0;
  font-size: 12px;
  color: var(--el-text-color-regular);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.ws-pane.active .ws-pane-title {
  color: var(--el-color-primary);
  font-weight: 500;
}
.ws-pane-spacer {
  flex: 1;
}
.ws-pane-remove {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 20px;
  height: 20px;
  padding: 0;
  border: none;
  border-radius: var(--app-radius-xs);
  background: transparent;
  color: var(--el-text-color-secondary);
  font-size: 12px;
  cursor: pointer;
  flex-shrink: 0;
  transition: color 0.15s ease, background-color 0.15s ease;
}
.ws-pane-remove:hover {
  color: var(--el-color-primary);
  background: var(--el-fill-color);
}
.ws-pane-body {
  flex: 1;
  min-height: 0;
  min-width: 0;
  display: flex;
}
.ws-pane-body > * {
  flex: 1;
  min-width: 0;
  min-height: 0;
}
</style>
