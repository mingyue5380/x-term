<script setup lang="ts">
import { computed, nextTick, onActivated, onBeforeUnmount, onDeactivated, provide, reactive, ref, watch } from "vue";
import {
  useTerminalsStore,
  type TerminalPaneState,
  type TerminalTab,
} from "@/stores/terminals";
import { useSettingsStore } from "@/stores/settings";
import TerminalPane from "@/components/TerminalPane.vue";
import SplitArea from "@/components/SplitArea.vue";
import WorkspaceSplitLayout from "@/components/WorkspaceSplitLayout.vue";
import MonitorPanel from "@/components/MonitorPanel.vue";
import AiPanel from "@/components/AiPanel.vue";
import TabBar, { type TabBarItem } from "@/components/TabBar.vue";
import { ElMessage, ElMessageBox } from "element-plus";
import { eventToCombo, isModifierOnly, matchesCombo } from "@/utils/shortcut";
import { useMenuKeyboard } from "@/composables/useMenuKeyboard";
import type { ShortcutCommand } from "@/api/types";
import type { SplitDirection } from "@/utils/splitLayout";

// KeepAlive 按 name 匹配缓存本组件（保留终端助手面板状态）。
defineOptions({ name: "Workspace" });

const terminals = useTerminalsStore();
const settings = useSettingsStore();

/** 当前活动页签（终端或服务器监控）。 */
const active = computed(() =>
  terminals.tabs.find((t) => t.id === terminals.activeTabId)
);

/** 当前活动终端页签（终端专属动作/工具栏作用对象；监控页签时为 undefined）。 */
const activeTerminal = computed(() =>
  active.value?.kind === "terminal" ? active.value : undefined
);

// 各窗格的 TerminalPane 引用（按 `tabId::paneId` 复合键索引——instanceId
// 在重连时会更换，用它做 key 会在重连瞬间误删新引用；窗格 id 永不变化）。
// reactive Map 保证增删触发 activePaneRef 重新求值。
const paneRefs = reactive(new Map<string, InstanceType<typeof TerminalPane>>());

/** TerminalPaneItem 经 inject 调用：登记/移除窗格的 TerminalPane 实例。 */
provide("xterm:registerPaneRef", (tabId: string, paneId: string, el: unknown) => {
  const key = `${tabId}::${paneId}`;
  if (el) paneRefs.set(key, el as InstanceType<typeof TerminalPane>);
  else paneRefs.delete(key);
});

/** 当前活动窗格的 pane 引用（工具动作作用于它；监控页签时为 undefined）。 */
const activePaneRef = computed(() => {
  const t = active.value;
  if (!t || t.kind !== "terminal" || !t.activePaneId) return undefined;
  return paneRefs.get(`${t.id}::${t.activePaneId}`);
});

// 程序化激活页签/窗格后把焦点交给新活动 pane：只有用户手动点 tab 才走
// TabBar @select 的 focus 路径，复制标签页 / 克隆通道 / 会话树连接 / 重连 /
// 关闭后回退邻 tab / 拆分窗格都无人还焦。watch 兜底覆盖全部路径（含
// @select，重复 focus 无害）。activeId 覆盖"活动窗格的实例就绪"（拆分出的
// 新窗格连接完成后自动聚焦）。
watch(
  [() => terminals.activeTabId, () => terminals.activeId],
  () => {
    void nextTick(() => {
      // 焦点已在其它文本输入上下文（AI 面板输入框、搜索框、对话框等）时不抢：
      // 后台连接完成的自动激活不该打断用户正在进行的输入。点击其它窗格时
      // xterm 自身已完成聚焦，这里跳过同样安全。
      const el = document.activeElement as HTMLElement | null;
      if (
        el &&
        el !== document.body &&
        (el.tagName === "INPUT" ||
          el.tagName === "TEXTAREA" ||
          el.isContentEditable)
      ) {
        return;
      }
      // 监控页签 / 占位页签没有 pane（activePaneRef 为 undefined）——安全 no-op。
      activePaneRef.value?.focus();
    });
  },
);

// --- Tab 栏（共享 TabBar 组件） ---------------------------------------------

/**
 * TabBar 的激活键：当前活动 tab 的稳定 id。
 *
 * TabBar 的键统一用 tab.id（创建时生成、永不变化、同一会话多开也唯一）——
 * 原复合键 `instanceId || session.id` 在复制通道/同会话多开时有歧义：占位
 * tab 的键等于源 tab 的 session.id，点击/关闭占位会命中源 tab（关错对象）。
 */
const activeTabKey = computed(() => terminals.activeTabId ?? "");

/** 映射为 TabBar 的数据抽象（键 = 稳定 tab.id，见 activeTabKey 说明）。 */
const tabItems = computed<TabBarItem[]>(() =>
  terminals.tabs.map((t) => ({
    key: t.id,
    // 重命名（右键菜单）只覆盖本页签的显示标题；displayTitle 已处理回退。
    title: t.displayTitle,
    // 监控页签无连接状态语义：用图标区分、不显示状态圆点（面板内容才是状态）。
    icon: t.kind === "monitor" ? "DataLine" : undefined,
    hideDot: t.kind === "monitor",
    connecting: t.connecting,
    disconnected: t.disconnected,
    // 「复制」/「复制 SSH 通道」：仅终端页签（监控页签无连接可复制）。
    // 按活动窗格的会话判断：页签合并后活动窗格可能来自其它会话。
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
    // 「重命名」：终端与监控页签均可（只改显示标题，与会话配置无关）。
    renamable: true,
    // 「断开连接」：存在已连接窗格，且没有连接中/重连中的窗格（重连进行中
    // 无法取消，此时不提供断开入口，避免误导）。
    disconnectable:
      t.kind === "terminal" &&
      !t.panes.some((p) => p.connecting || p.reconnecting) &&
      t.panes.some((p) => !!p.instanceId && !p.disconnected),
    // 「连接」：任一窗格已断开（断开覆盖层可手动关闭，标签右键保留
    // 统一重连入口；主动断开不弹覆盖层时尤其依赖这里）。
    connectable: t.kind === "terminal" && t.panes.some((p) => p.disconnected),
    // 当前是否在工作区分屏中同屏显示（非活动页签也可同时可见）。
    inSplit: terminals.visibleTabIds.includes(t.id),
  })),
);

// --- 页签关闭（连接中的页签先确认） ------------------------------------------

/** 页签是否仍处于连接状态（至少一个窗格持有已建立且未断开的后端实例）。
 *  监控页签与连接中/已断开/认证失败的占位页签不算——无可断开的活跃连接。 */
function isTabConnected(t: TerminalTab): boolean {
  return t.kind === "terminal" && t.panes.some((p) => p.instanceId && !p.disconnected);
}

/** 确认框互斥标记：MessageBox 打开期间 Ctrl+W 等快捷键仍会触发关闭请求，
 *  避免确认框上再叠一个确认框（重复请求视为取消）。 */
let closeConfirmOpen = false;

/** 连接中的页签关闭前弹确认；返回是否确认关闭。 */
async function confirmCloseConnected(message: string): Promise<boolean> {
  if (closeConfirmOpen) return false;
  closeConfirmOpen = true;
  try {
    await ElMessageBox.confirm(message, "确认关闭", {
      type: "warning",
      confirmButtonText: "确认关闭",
      cancelButtonText: "取消",
    });
    return true;
  } catch {
    return false; /* 用户取消 */
  } finally {
    closeConfirmOpen = false;
  }
}

/**
 * 关闭单个页签（用户关闭操作的统一入口）：仍处于连接状态的页签先弹确认，
 * 确认后才关闭；未连接/已断开/监控页签直接关闭。用户取消时不关。
 */
async function requestCloseTab(tabId: string): Promise<boolean> {
  const t = terminals.tabs.find((x) => x.id === tabId);
  if (!t) return false;
  if (isTabConnected(t)) {
    const ok = await confirmCloseConnected(
      `「${t.displayTitle}」仍处于连接状态，关闭将断开连接。`,
    );
    if (!ok) return false;
  }
  return terminals.close(tabId);
}

/** 关闭一批页签（「关闭其他」/「关闭全部」）：任一目标仍连接则弹一次确认。 */
async function requestCloseTabs(targets: TerminalTab[]): Promise<void> {
  const connected = targets.filter(isTabConnected);
  if (connected.length > 0) {
    const who =
      connected.length === 1
        ? `「${connected[0].displayTitle}」`
        : `${connected.length} 个页签`;
    const ok = await confirmCloseConnected(`${who}仍处于连接状态，关闭将断开连接。`);
    if (!ok) return;
  }
  for (const x of targets) {
    void terminals.close(x.id);
  }
}

/** TerminalPaneItem 经 inject 调用：请求关闭窗格。最后一个窗格的关闭等于
 *  关闭整个页签，走 requestCloseTab 的确认流程（连接中先确认）；多窗格时
 *  直接关窗格。与 xterm:registerPaneRef 同款注入模式，确认逻辑集中在
 *  Workspace 一处。 */
provide("xterm:requestClosePane", (tab: TerminalTab, paneId: string) => {
  if (tab.panes.length <= 1) void requestCloseTab(tab.id);
  else void terminals.closePane(tab, paneId);
});

/**
 * 依次重连页签内指定窗格（标签右键「连接」）。
 *
 * 刻意使用既有的 reconnect 动作而不是 store 里新增的批量方法：开发态 HMR
 * 下 Pinia 可能仍持有旧 store 实例，新方法不存在会让点击静默失效。
 */
async function reconnectPanes(tab: TerminalTab, panes: TerminalPaneState[]) {
  const activePaneId = tab.activePaneId;
  for (const pane of panes) {
    try {
      await terminals.reconnect(pane.instanceId);
    } catch (e) {
      // 非认证错误已写入 pane.error（覆盖层展示），这里留日志便于排查。
      console.error("重连窗格失败:", e);
    }
    // 认证挑战弹窗是单例：先处理当前窗格，其余留待用户再次「连接」。
    if (terminals.manualAuth) break;
  }
  // reconnect 成功会把活动窗格切到刚连上的窗格；批量结束后还原原焦点。
  terminals.setActivePane(tab, activePaneId);
}

/**
 * TabBar 右键菜单命令（作用于对应 tab）。
 *
 * key 为 TabBar 的键（稳定 tab.id）；保留复合键兜底以防过期引用。
 */
function onTabMenuCommand(cmd: string, key: string) {
  const t = terminals.tabs.find(
    (x) => x.id === key || (x.kind === "terminal" && (x.instanceId || x.session.id) === key)
  );
  if (!t) return;
  // 终端专属命令（复制/克隆通道/重连）：监控页签无连接，直接忽略
  // （菜单项也已按 duplicable/cloneable 隐藏，这里兜底防误触发）。
  const isTerminal = t.kind === "terminal";
  switch (cmd) {
    case "cloneChannel":
      if (!isTerminal) break;
      // 复制 SSH 通道：在同一条已认证连接上开新 channel（不重新认证，二次
      // 认证服务器无需再输口令码）；源未连接/克隆失败时由 cloneChannel
      // 回退全量重连。
      terminals
        .cloneChannel(t)
        .catch((e) => ElMessage.error("复制 SSH 通道失败: " + String(e)));
      break;
    case "duplicate":
      if (!isTerminal) break;
      // 复制：用同一会话配置新开一条**独立连接**的终端标签页（重新认证）。
      // Sidebar 的"复制"复制的是配置记录，这里是运行时新开连接。按活动
      // 窗格的会话复制（页签合并后可能不同于 tab.session）。
      terminals
        .open(t.activeSession)
        .catch((e) => ElMessage.error("打开终端失败: " + String(e)));
      break;
    case "rename":
      // 重命名：只改本页签显示标题（customTitle），不回写会话配置。
      void promptRename(t);
      break;
    case "close":
      void requestCloseTab(t.id);
      break;
    case "closeOthers":
      void requestCloseTabs(terminals.tabs.filter((x) => x !== t));
      break;
    case "closeAll":
      void requestCloseTabs([...terminals.tabs]);
      break;
    case "reconnect": {
      // 连接页签内所有已断开窗格（主动断开不弹覆盖层，这里是统一入口）。
      if (!isTerminal) break;
      const disconnected = t.panes.filter((p) => !!p.instanceId && p.disconnected);
      if (disconnected.length === 0) {
        ElMessage.warning("该页签没有可连接的终端");
        break;
      }
      // 先切到该页签：连接进度/失败原因都在窗格覆盖层里，后台页签看不到。
      terminals.setActive(t.id);
      const candidates = disconnected.filter((p) => !p.reconnecting);
      if (candidates.length === 0) {
        ElMessage.info("正在重连中，请稍候…");
        break;
      }
      // 菜单点击后先给即时反馈，避免慢速重连被当成"按钮没反应"。
      ElMessage.info("正在连接终端…");
      void reconnectPanes(t, candidates);
      break;
    }
    case "disconnect":
      // 断开全部窗格连接但保留页签：之后可从窗格覆盖层或本菜单重新连接。
      if (isTerminal) void terminals.disconnectTab(t);
      break;
  }
}

/**
 * 重命名弹窗（右键菜单「重命名」）：预填当前显示标题，确认后写入 tab 的
 * customTitle。清空保存 = 恢复默认标题；取消不改动。
 */
async function promptRename(t: TerminalTab) {
  const current = t.displayTitle;
  try {
    const { value } = await ElMessageBox.prompt("页签标题（留空恢复默认）", "重命名", {
      inputValue: current,
      confirmButtonText: "确定",
      cancelButtonText: "取消",
    });
    terminals.renameTab(t.id, value ?? "");
  } catch {
    /* 用户取消 */
  }
}

// 工具栏动作。
function clearActive() {
  activePaneRef.value?.clear();
  activePaneRef.value?.focus();
}
async function reconnectActive() {
  const t = activeTerminal.value;
  if (!t?.instanceId) return;
  try {
    await terminals.reconnect(t.instanceId);
  } catch (e) {
    /* 错误已存进窗格 error */
  }
}
function zoom(delta: number) {
  // 作用于活动面板的字号覆盖（每 tab 独立、不写全局设置、不持久化）。
  activePaneRef.value?.zoomFont(delta);
}

// --- 分屏 + 广播输入 ------------------------------------------------------

/** 工具栏/快捷键触发：拆分活动窗格（row=右侧 / col=下侧）。 */
function splitActive(dir: SplitDirection) {
  const t = activeTerminal.value;
  if (t) void terminals.splitPane(t, dir);
}

/** 「更多」菜单命令：分屏/广播/清屏/字号统一从这里触发。 */
function onMoreCommand(cmd: string) {
  switch (cmd) {
    case "split-row":
      splitActive("row");
      break;
    case "split-col":
      splitActive("col");
      break;
    case "broadcast":
      terminals.toggleBroadcast();
      // 菜单点击/el-dropdown 会带走焦点：归还给终端，用户可继续输入。
      activePaneRef.value?.focus();
      break;
    case "clear":
      clearActive();
      break;
    case "zoom-in":
      zoom(1);
      activePaneRef.value?.focus();
      break;
    case "zoom-out":
      zoom(-1);
      activePaneRef.value?.focus();
      break;
  }
}

// --- 拖拽标签分屏（工作区多页签同屏） ------------------------------------
// TabBar 用 Pointer Events 驱动拖拽：
// - dragStart/dragMove/contentDrop 由 TabBar 发出；
// - 指针在本标签条上时 TabBar 自己排序（overOwnStrip=true）；
// - 指针在标签条外时这里用 elementFromPoint 计算落点，松手把来源页签移到
//   目标面板的某一侧，让多个终端页同屏显示。
// 拖到自己所在面板不做任何事（不复制出第二份连接）。

/** 正在拖拽的页签 id。 */
const dragTabKey = ref<string | null>(null);

/** 落点覆盖层几何（相对 .panes 容器的 px）与提示文案。 */
const dropPreview = ref<{
  left: number;
  top: number;
  width: number;
  height: number;
} | null>(null);
const dropHint = ref("");

const panesRef = ref<HTMLElement | null>(null);

function clearDropPreview() {
  dropPreview.value = null;
  dropHint.value = "";
}

function onTabDragStart(key: string) {
  dragTabKey.value = key;
  // 上一次拖拽若在异常路径下结束，可能残留落点预览；新拖拽从干净状态开始。
  clearDropPreview();
}

function onTabDragEnd() {
  dragTabKey.value = null;
  clearDropPreview();
}

/** 从指针下元素解析工作区面板（页签 id）。 */
function tabIdFromElement(el: HTMLElement | null): string | null {
  const paneEl = el?.closest?.("[data-tab-id]") as HTMLElement | null;
  if (paneEl?.dataset.tabId) return paneEl.dataset.tabId;
  const leafEl = el?.closest?.("[data-split-leaf]") as HTMLElement | null;
  return leafEl?.dataset.splitLeaf ?? null;
}

/**
 * 计算分屏落点（client 坐标）。指针不在终端内容区时返回 null。
 * 覆盖层高亮**来源页签将落入**的那一半，提示文案说明插入方向。
 */
function computeDropInfo(clientX: number, clientY: number) {
  const root = panesRef.value;
  if (!root) return null;
  const el = document.elementFromPoint(clientX, clientY) as HTMLElement | null;
  if (!el || !root.contains(el)) return null;
  const visible = terminals.visibleTabIds;
  let targetTabId = tabIdFromElement(el);
  if (!targetTabId || !visible.includes(targetTabId)) {
    targetTabId =
      terminals.activeTabId && visible.includes(terminals.activeTabId)
        ? terminals.activeTabId
        : visible[0] ?? "";
  }
  if (!targetTabId) return null;
  const paneEl = root.querySelector<HTMLElement>(`[data-tab-id="${targetTabId}"]`);
  // 覆盖层只盖内容区（不含分屏面板头），与参考实现的分栏预览一致。
  const bodyEl = paneEl?.querySelector<HTMLElement>(".ws-pane-body");
  const rect = (bodyEl ?? paneEl ?? root).getBoundingClientRect();
  if (rect.width <= 0 || rect.height <= 0) return null;
  const dx = (clientX - (rect.left + rect.width / 2)) / rect.width;
  const dy = (clientY - (rect.top + rect.height / 2)) / rect.height;
  const horizontal = Math.abs(dx) >= Math.abs(dy);
  const dir: SplitDirection = horizontal ? "row" : "col";
  const before = horizontal ? dx < 0 : dy < 0;
  const base = root.getBoundingClientRect();
  const left = rect.left - base.left;
  const top = rect.top - base.top;
  const preview = horizontal
    ? {
        left: before ? left : left + rect.width / 2,
        top,
        width: rect.width / 2,
        height: rect.height,
      }
    : {
        left,
        top: before ? top : top + rect.height / 2,
        width: rect.width,
        height: rect.height / 2,
      };
  const hint = horizontal
    ? before
      ? "松开：移到左侧分屏"
      : "松开：移到右侧分屏"
    : before
      ? "松开：移到上方分屏"
      : "松开：移到下方分屏";
  return { targetTabId, dir, before, preview, hint };
}

/** 拖拽中：更新落点预览（指针在本标签条上时由 TabBar 排序，清掉内容预览）。 */
function onTabDragMove(key: string, x: number, y: number, overStrip: boolean) {
  if (overStrip) {
    clearDropPreview();
    return;
  }
  const info = computeDropInfo(x, y);
  // 拖到自己所在面板：不显示落点，也不会复制出第二份。
  if (!info || info.targetTabId === key) {
    clearDropPreview();
    return;
  }
  dropPreview.value = info.preview;
  dropHint.value = info.hint;
}

/** 拖拽在标签条外松手：按最终指针位置计算落点并移动页签。 */
function onContentDrop(key: string, x: number, y: number) {
  const info = computeDropInfo(x, y);
  clearDropPreview();
  if (!info) return;
  if (info.targetTabId === key) {
    // 拖的是当前正在显示的标签：无处可移动，也不会复制出第二份连接。
    ElMessage.info("当前标签已在显示中；请把其它标签拖入终端区域分屏");
    return;
  }
  // 把来源页签移动到落点侧；已在分屏中是重排，隐藏页签则加入分屏。
  if (terminals.splitWorkspaceTab(key, info.targetTabId, info.dir, info.before)) {
    // 拖拽起点在标签栏，焦点不在终端：落位后把焦点还给被移动的终端。
    void nextTick(() => activePaneRef.value?.focus());
  }
}

/** 点击工作区分屏面板：切换活动页签并把键盘焦点交还给该面板里的终端。 */
function activateWorkspaceTab(tabId: string) {
  terminals.setActive(tabId);
  // 只有焦点，不做 refit：refit 会触发 resize IPC，点击终端任意位置都
  // 重发 SIGWINCH 没有必要。
  void nextTick(() => activePaneRef.value?.focus());
}

/**
 * 窗格原始按键 → 广播路由：开启广播后同步到同页签其它已连接窗格。
 * 源窗格已自行写入（TerminalPane.onData），目标窗格走 receiveBroadcast
 * （影子缓冲同步 + 写远端，不触发建议/焦点副作用）。
 */
function onPaneInput(tab: TerminalTab, fromPaneId: string, data: string) {
  if (!terminals.broadcastInput) return;
  for (const p of tab.panes) {
    if (p.id === fromPaneId || !p.instanceId) continue;
    paneRefs.get(`${tab.id}::${p.id}`)?.receiveBroadcast(data);
  }
}

// --- 快捷命令栏 ---------------------------------------------------------

/** 当前激活的分组标签（"__all__" 表示全部）。 */
const activeGroup = ref("__all__");

/** 是否存在多个分组（决定是否显示标签行）。 */
const hasGroups = computed(() => settings.shortcutGroups.length > 0);

/** 当前标签下可见的快捷命令。 */
const visibleShortcuts = computed(() => {
  if (activeGroup.value === "__all__") return settings.shortcuts;
  return settings.shortcuts.filter((sc) => sc.group === activeGroup.value);
});

/** 把命令文本中的占位符 {host}/{user}/{port} 按当前活动窗格的会话替换。 */
function resolveCommand(cmd: string): string {
  const s = activeTerminal.value?.activeSession ?? active.value?.session;
  // 本地终端无会话配置（合成占位 Session），跳过占位符替换。
  if (!s || s.protocol === "local") return cmd;
  return cmd
    .replaceAll("{host}", s.host)
    .replaceAll("{user}", s.username)
    .replaceAll("{port}", String(s.port));
}

/** 打开本地终端标签页（默认 shell 在设置中配置）。 */
async function openLocalTerminal() {
  try {
    await terminals.openLocal();
  } catch (e) {
    // "连接已取消"（连接期间关闭 tab）静默——不是失败。
    if (String(e).includes("连接已取消")) return;
    ElMessage.error(String(e));
  }
}

/** 向活动终端发送一条快捷命令（开启广播时同步到本页签全部已连接窗格）。 */
function runShortcut(sc: ShortcutCommand) {
  const t = activeTerminal.value;
  if (!t?.instanceId) return;
  const cmd = resolveCommand(sc.command);
  if (terminals.broadcastInput && t.panes.length > 1) {
    for (const p of t.panes) {
      if (p.instanceId) paneRefs.get(`${t.id}::${p.id}`)?.sendCommand(cmd);
    }
    return;
  }
  activePaneRef.value?.sendCommand(cmd);
}

// --- 快捷命令栏：展开/折叠（状态持久化） --------------------------------

/** 展开状态来自设置（持久化，重启后保持）。 */
const scExpanded = computed(() => settings.shortcutBarExpanded);

function toggleScExpand() {
  settings.shortcutBarExpanded = !settings.shortcutBarExpanded;
  void settings.save();
}

// --- 快捷命令栏：在终端直接添加快捷命令 ----------------------------------

/** 添加命令弹窗（位于分组标签行右侧的 + 按钮）。 */
const addVisible = ref(false);
const newScLabel = ref("");
const newScCommand = ref("");
const newScGroup = ref("");

/** 尽力从终端当前行剥离 shell 提示符，得到用户输入的命令。 */
function stripPrompt(line: string): string {
  const s = line.replace(/\s+$/, "");
  // 提示符常见形态：user@host:~$ / root@host:/opt# / [user@host ~]$ / C:\> / ❯ 等。
  // 特征：提示符字符（$ # % > ❯ λ ➜）后跟空白，且其前含 @、:、]、~、/ 或形如盘符。
  const matches = [...s.matchAll(/[#$%>❯λ➜]\s+/g)];
  for (let i = matches.length - 1; i >= 0; i--) {
    const m = matches[i];
    const before = s.slice(0, m.index);
    if (/[@:\]~/]/.test(before) || /^[A-Za-z]:\\?$/.test(before)) {
      return s.slice(m.index! + m[0].length).trimStart();
    }
  }
  return s;
}

/** 点击 +：预填当前终端输入的命令，打开添加弹窗。 */
function openAddShortcut() {
  const line = activePaneRef.value?.getCurrentLine() ?? "";
  newScCommand.value = stripPrompt(line);
  newScLabel.value = newScCommand.value.split(/\s+/)[0] || "新命令";
  newScGroup.value = activeGroup.value === "__all__" ? "" : activeGroup.value;
  addVisible.value = true;
}

/** 保存新快捷命令（写入设置持久化）。 */
async function saveNewShortcut() {
  const command = newScCommand.value.trim();
  const label = newScLabel.value.trim();
  if (!label && !command) {
    ElMessage.warning("名称和命令不能同时为空");
    return;
  }
  const finalLabel = label || command || "新命令";
  const group = newScGroup.value.trim();
  if (group && !settings.shortcutGroups.includes(group)) {
    settings.addShortcutGroup(group);
  }
  const id = settings.addShortcut(group || undefined);
  settings.updateShortcut(id, { label: finalLabel, command, shortcut: null });
  addVisible.value = false;
  await settings.save();
  ElMessage.success(`已添加快捷命令「${finalLabel}」`);
}

// --- 快捷命令栏：右键编辑 ---------------------------------------------------

/** 右键菜单浮层的估算尺寸（钳制坐标用）。 */
const SC_MENU_W = 96;
const SC_MENU_H = 44;

/** 右键菜单状态（命令按钮上右键弹出「编辑」，结构对齐 TabBar 的菜单）。 */
const scMenu = ref<{ x: number; y: number; sc: ShortcutCommand | null }>({
  x: 0,
  y: 0,
  sc: null,
});
/** 菜单根元素（键盘导航用）。 */
const scMenuEl = ref<HTMLElement | null>(null);

function onScContextMenu(sc: ShortcutCommand, e: MouseEvent) {
  // 窗口右/下边缘右键时钳制坐标，避免菜单超出视口被裁掉。
  scMenu.value = {
    x: Math.min(e.clientX, window.innerWidth - SC_MENU_W - 8),
    y: Math.min(e.clientY, window.innerHeight - SC_MENU_H - 8),
    sc,
  };
  void focusScFirst();
}
function closeScMenu() {
  scMenu.value.sc = null;
}

const {
  focusFirst: focusScFirst,
  onKeydown: onScMenuKeydown,
  onItemKeydown: onScMenuItemKeydown,
} = useMenuKeyboard(scMenuEl, closeScMenu);

/** 点击菜单外任意处 / Esc 关闭（随页面激活注册，见 onActivated）。 */
function onScMenuWindowClick() {
  closeScMenu();
}
function onScMenuWindowKeydown(e: KeyboardEvent) {
  if (e.key === "Escape") closeScMenu();
}

/** 编辑弹窗状态（右键菜单「编辑」打开）。 */
const editVisible = ref(false);
const editId = ref("");
const editCommand = ref("");
const editLabel = ref("");
const editGroup = ref("");

function onScMenuEdit() {
  const sc = scMenu.value.sc;
  closeScMenu();
  if (sc) openEditSc(sc);
}

/** 打开编辑弹窗：预填现有值（shortcut 按键绑定不在表单中，保持原值）。 */
function openEditSc(sc: ShortcutCommand) {
  editId.value = sc.id;
  editCommand.value = sc.command;
  editLabel.value = sc.label;
  editGroup.value = sc.group ?? "";
  editVisible.value = true;
}

/** 保存编辑：更新命令/名称/分组（校验与回退规则与添加一致），持久化。 */
async function saveEditSc() {
  const command = editCommand.value.trim();
  const label = editLabel.value.trim();
  if (!label && !command) {
    ElMessage.warning("名称和命令不能同时为空");
    return;
  }
  const group = editGroup.value.trim();
  if (group && !settings.shortcutGroups.includes(group)) {
    settings.addShortcutGroup(group);
  }
  settings.updateShortcut(editId.value, {
    label: label || command || "新命令",
    command,
    group: group || null,
  });
  editVisible.value = false;
  await settings.save();
  ElMessage.success("快捷命令已更新");
}

/** 用于全局快捷键监听（自定义快捷命令）。 */
function onGlobalKeydown(e: KeyboardEvent) {
  // 长按连发（e.repeat）只响应首次按键，避免自定义命令被连续执行。
  if (e.repeat) return;
  const target = e.target as HTMLElement | null;
  // 是否聚焦在可编辑元素（AI 输入框/搜索框，以及 xterm 的隐藏 textarea——
  // 后者同样是 TEXTAREA，用 inXterm 区分）。
  const isEditable =
    !!target &&
    (target.tagName === "INPUT" ||
      target.tagName === "TEXTAREA" ||
      target.isContentEditable);
  const inXterm = !!target?.closest(".xterm-wrap");

  // 关闭当前标签（默认 Ctrl+W）：焦点在终端画布内时事件源是 xterm 的隐藏
  // textarea，必须在此捕获阶段拦截 + stopPropagation——xterm 收不到就不会
  // 把 Ctrl+W（\x17 删词）发往远端。**其它可编辑元素**（AI 输入框/搜索框）
  // 放行原按键，不再误关标签。拦截与否跟随「设置 → 快捷键」的 closeTab
  // 绑定：用户清除/改绑后这里不再抢按键。
  const closeTabCombo = settings.getAppShortcut("closeTab");
  if (closeTabCombo && matchesCombo(e, closeTabCombo) && (!isEditable || inXterm)) {
    if (!active.value) return;
    e.preventDefault();
    e.stopPropagation();
    void requestCloseTab(active.value.id);
    return;
  }
  // --- 分屏窗格快捷键（固定 Alt+Shift 组合，参考 Windows Terminal） ---
  // 焦点在终端画布内（xterm 隐藏 textarea）也响应——Alt+Shift 组合与终端
  // 应用冲突少；捕获阶段拦截防止 Alt 转义序列发给远端。
  if (e.altKey && e.shiftKey && !e.ctrlKey && !e.metaKey && (!isEditable || inXterm)) {
    const t = activeTerminal.value;
    if (t) {
      let handled = true;
      if (e.key === "+" || e.key === "=") {
        void terminals.splitPane(t, "row");
      } else if (e.key === "-" || e.key === "_") {
        void terminals.splitPane(t, "col");
      } else if (e.key === "w" || e.key === "W") {
        // 关闭活动窗格：最后一个窗格 = 关闭整个页签，走确认流程
        // （连接中的页签先弹确认，见 requestClosePane 注入说明）。
        if (t.panes.length <= 1) void requestCloseTab(t.id);
        else void terminals.closePane(t, t.activePaneId);
      } else if (e.key === "Enter") {
        terminals.toggleZoomPane(t, t.activePaneId);
      } else if (e.key === "b" || e.key === "B") {
        terminals.toggleBroadcast();
      } else if (e.key === "ArrowRight" || e.key === "ArrowDown") {
        terminals.focusPaneRelative(t, 1);
      } else if (e.key === "ArrowLeft" || e.key === "ArrowUp") {
        terminals.focusPaneRelative(t, -1);
      } else {
        handled = false;
      }
      if (handled) {
        e.preventDefault();
        e.stopPropagation();
        return;
      }
    }
  }
  // 其余快捷键仅当聚焦在 body 或非可编辑元素时响应，避免与输入框冲突。
  if (isEditable) return;
  const combo = eventToCombo(e);
  if (!combo || isModifierOnly(combo)) return;
  const hit = settings.shortcuts.find((s) => s.shortcut && s.shortcut === combo);
  if (hit) {
    e.preventDefault();
    runShortcut(hit);
    return;
  }
  // 内置标签快捷键（用户自定义命令未占用时生效，与桌面页一致）：
  // Ctrl+1~9 切换标签。焦点在终端画布内时让给远端（终端应用的 Ctrl+组合
  // 冲突更少，且切换有会话侧栏可用）。
  if ((e.ctrlKey || e.metaKey) && !e.altKey) {
    if (!inXterm) {
      if (/^[1-9]$/.test(e.key)) {
        const idx = Number(e.key) - 1;
        const tab = terminals.tabs[idx];
        if (tab) {
          e.preventDefault();
          terminals.setActive(tab.id);
        }
      }
    }
  }
}

// 本组件被 KeepAlive 缓存（MainLayout），切到其他页面时不会卸载——若在
// onMounted 里注册全局监听，切走后自定义命令快捷键仍会在后台终端执行命令。
// 改为随页面激活/停用注册/注销（tab 右键菜单的关闭监听由 TabBar 组件自理）。
// 注册用捕获阶段：Ctrl+W 要抢在 xterm 的 textarea 处理之前拦截（否则删词
// 已发往远端，关标签变成"关标签 + 删远端一个词"）。
onActivated(() => {
  window.addEventListener("keydown", onGlobalKeydown, true);
  // 快捷命令右键菜单：点击任意处 / Esc 关闭（菜单浮层用）。
  window.addEventListener("click", onScMenuWindowClick);
  window.addEventListener("keydown", onScMenuWindowKeydown);
});
onDeactivated(() => {
  window.removeEventListener("keydown", onGlobalKeydown, true);
  window.removeEventListener("click", onScMenuWindowClick);
  window.removeEventListener("keydown", onScMenuWindowKeydown);
  // 切页时关闭菜单：KeepAlive 缓存的 DOM 会原样带回来，避免残留打开状态。
  closeScMenu();
  // 拖拽状态兜底清理（正常拖拽会在指针松开时结束；切页时不留提示/落点）。
  dragTabKey.value = null;
  clearDropPreview();
});
// 兜底：组件真正销毁（如应用退出）时确保清理。
onBeforeUnmount(() => {
  window.removeEventListener("keydown", onGlobalKeydown, true);
});
</script>

<template>
  <div class="workspace">
    <div class="tab-bar">
      <TabBar
        :tabs="tabItems"
        :active-key="activeTabKey"
        empty-hint="从左侧会话树双击连接"
        @select="
          (k) => {
            terminals.setActive(k);
            // 切 tab 后把焦点交给新活动终端：否则焦点留在隐藏的旧 pane 的
            // textarea 上，新终端光标不显示（要再点一下才有）。
            void nextTick(() => activePaneRef?.focus());
            // 二次校验列宽：恢复可见瞬间的首次 fit 可能取到半布局的失效
            // 测量（cols 偏小且停留），与 PTY 列宽不一致会让 shell 局部重绘
            // 错位出残影。布局稳定后由 pane 重新对齐一次。
            void nextTick(() => activePaneRef?.refit());
          }
        "
        @close="(k) => void requestCloseTab(k)"
        @move="(from, to, before) => terminals.moveTab(from, to, before)"
        @command="onTabMenuCommand"
        @drag-start="onTabDragStart"
        @drag-move="onTabDragMove"
        @content-drop="onContentDrop"
        @drag-end="onTabDragEnd"
      />
      <!-- 本地终端：常驻图标按钮，无论有无会话都可用 -->
      <button
        class="local-term-btn"
        title="打开本地终端（默认 Shell 可在设置中配置）"
        aria-label="打开本地终端"
        @click="openLocalTerminal"
      >
        <el-icon><Monitor /></el-icon>
      </button>
      <!-- 终端工具栏（仅终端页签；监控页签无清屏/字号/重连语义）。
           分屏/广播/清屏/字号统一收进「更多」菜单，顶栏保持简洁；
           分屏首选手势 = 把页签拖到终端内容区（左/右/上/下四向落点），
           页签会移动到该侧、多个终端页同屏显示；面板头「−」可移出分屏。 -->
      <div v-if="activeTerminal" class="term-toolbar">
        <el-tooltip content="重连" placement="bottom" v-if="activeTerminal.disconnected">
          <el-button class="tool-btn" link :loading="activeTerminal.reconnecting" @click="reconnectActive">
            <el-icon><Refresh /></el-icon>
          </el-button>
        </el-tooltip>
        <el-dropdown trigger="click" placement="bottom-end" @command="onMoreCommand">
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
              <el-dropdown-item command="clear" :icon="'Delete'">
                清屏
              </el-dropdown-item>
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
    <div class="workspace-body">
      <!-- 拖拽页签到此区域可分屏：把该页签移到落点侧，与目标页签同时显示 -->
      <div ref="panesRef" class="panes">
        <WorkspaceSplitLayout
          v-if="terminals.tabs.length > 0"
          :layout="terminals.workspaceLayout"
          :tabs="terminals.tabs"
          :active-tab-id="terminals.activeTabId"
          @activate="activateWorkspaceTab"
          @remove="terminals.removeTabFromWorkspace"
        >
          <template #tab="{ tab }">
            <!-- 服务器监控页签：自建 SSH 连接采集，与终端实例无关；隐藏时仍
                 挂载以持续采集（曲线不中断），关闭页签即卸载停止 -->
            <div v-if="tab.kind === 'monitor'" class="monitor-pane">
              <MonitorPanel :session-config-id="tab.session.id" />
            </div>
            <!-- 终端页签：分屏窗格树 + 稳定挂载的窗格实例（连接中/失败/断开
                 重连等状态由各窗格内部渲染） -->
            <SplitArea
              v-else
              :tab="tab"
              @pane-input="(pid: string, d: string) => onPaneInput(tab, pid, d)"
            />
          </template>
        </WorkspaceSplitLayout>
        <div v-if="terminals.tabs.length === 0" class="workspace-empty">
          还没有打开任何终端。请从左侧会话树连接一台服务器。
        </div>
        <!-- 拖拽落点：高亮来源页签将落入的一半（分屏预览） -->
        <div v-if="dropPreview" class="split-drop-overlay" :style="dropPreview">
          <div class="split-drop-tint" />
          <span class="split-drop-pill">{{ dropHint }}</span>
        </div>
        <!-- 拖拽操作提示：跟随拖拽状态出现 -->
        <div v-if="dragTabKey" class="tab-drag-hint" aria-hidden>
          <el-icon><FullScreen /></el-icon>
          拖入其它标签到终端区域可分屏显示 · 拖到标签栏可排序
        </div>
      </div>
      <!-- 终端助手面板：仅在终端页显示，与 DB 助手完全隔离 -->
      <AiPanel domain="ssh" />
    </div>
    <!-- 终端底部快捷命令栏（仅终端页签；监控页签无终端可发命令）。
         收起时单行：分组标签 | 命令按钮（超出隐藏）| ＋ | 展开；
         展开时两行：首行 = 分组标签 + ＋ + 收起，命令按钮独占下方整行换行。 -->
    <div v-if="activeTerminal" class="shortcut-bar" :class="{ expanded: scExpanded }">
      <!-- 分组标签（无分组时不占位，命令按钮顶到最左） -->
      <div v-if="hasGroups" class="sc-tabs">
        <button
          class="sc-tab"
          :class="{ active: activeGroup === '__all__' }"
          @click="activeGroup = '__all__'"
        >
          全部
        </button>
        <button
          v-for="g in settings.shortcutGroups"
          :key="g"
          class="sc-tab"
          :class="{ active: activeGroup === g }"
          @click="activeGroup = g"
        >
          {{ g }}
        </button>
      </div>
      <!-- 命令按钮：收起时占满分组右侧剩余宽度、单行超出隐藏；展开时
           （order 后移到 ＋ / 收起 之后）独占一整行换行显示全部 -->
      <div class="sc-buttons">
        <el-tooltip
          v-for="sc in visibleShortcuts"
          :key="sc.id"
          :content="sc.shortcut ? `${sc.command}  (${sc.shortcut})` : sc.command"
          placement="top"
          :show-after="400"
        >
          <button
            class="sc-btn"
            title="右键编辑"
            @click="runShortcut(sc)"
            @contextmenu.prevent="(e: MouseEvent) => onScContextMenu(sc, e)"
          >
            <span class="sc-label">{{ sc.label }}</span>
            <span v-if="sc.shortcut" class="sc-key">{{ sc.shortcut }}</span>
          </button>
        </el-tooltip>
        <span v-if="visibleShortcuts.length === 0" class="sc-empty">
          {{ settings.shortcuts.length === 0 ? "暂无快捷命令，点击右侧 + 添加" : "该分组暂无命令" }}
        </span>
      </div>
      <!-- 添加命令弹窗：预填当前终端输入的命令（margin-left:auto 靠到行尾） -->
      <el-popover v-model:visible="addVisible" placement="top-start" :width="320" trigger="click">
        <div class="sc-add-form">
          <div class="sc-add-field">
            <span class="sc-add-label">命令</span>
            <el-input
              v-model="newScCommand"
              size="small"
              placeholder="要发送的命令"
              spellcheck="false"
            />
          </div>
          <div class="sc-add-field">
            <span class="sc-add-label">名称</span>
            <el-input
              v-model="newScLabel"
              size="small"
              placeholder="按钮显示名称（默认取命令首词）"
            />
          </div>
          <div class="sc-add-field">
            <span class="sc-add-label">分组</span>
            <el-select
              v-model="newScGroup"
              size="small"
              filterable
              allow-create
              default-first-option
              clearable
              placeholder="未分组"
              style="flex: 1"
            >
              <el-option v-for="g in settings.shortcutGroups" :key="g" :label="g" :value="g" />
            </el-select>
          </div>
          <div class="sc-add-actions">
            <el-button size="small" @click="addVisible = false">取消</el-button>
            <el-button size="small" type="primary" @click="saveNewShortcut">添加</el-button>
          </div>
        </div>
        <template #reference>
          <button class="sc-add" title="添加快捷命令">
            <el-icon><Plus /></el-icon>
          </button>
        </template>
      </el-popover>
      <!-- 展开/收起：添加按钮右侧 -->
      <button
        v-if="settings.shortcuts.length > 0"
        class="sc-toggle"
        :title="scExpanded ? '收起（单行显示）' : '展开（多行换行显示全部）'"
        @click="toggleScExpand"
      >
        <el-icon><component :is="scExpanded ? 'ArrowUp' : 'ArrowDown'" /></el-icon>
        <span>{{ scExpanded ? "收起" : "展开" }}</span>
      </button>
    </div>

    <!-- 快捷命令右键菜单（fixed 浮层，结构/样式对齐 TabBar 菜单） -->
    <div
      v-if="scMenu.sc"
      ref="scMenuEl"
      class="sc-menu"
      role="menu"
      tabindex="-1"
      :style="{ left: scMenu.x + 'px', top: scMenu.y + 'px' }"
      @keydown="onScMenuKeydown"
      @click.stop
    >
      <div
        class="sc-menu-item"
        role="menuitem"
        tabindex="-1"
        @keydown="onScMenuItemKeydown"
        @click="onScMenuEdit"
      >
        编辑
      </div>
    </div>

    <!-- 编辑快捷命令弹窗（右键菜单「编辑」）：字段与添加表单一致 -->
    <el-dialog v-model="editVisible" title="编辑快捷命令" width="360" append-to-body>
      <div class="sc-add-form">
        <div class="sc-add-field">
          <span class="sc-add-label">命令</span>
          <el-input
            v-model="editCommand"
            size="small"
            placeholder="要发送的命令"
            spellcheck="false"
          />
        </div>
        <div class="sc-add-field">
          <span class="sc-add-label">名称</span>
          <el-input
            v-model="editLabel"
            size="small"
            placeholder="按钮显示名称（默认取命令首词）"
          />
        </div>
        <div class="sc-add-field">
          <span class="sc-add-label">分组</span>
          <el-select
            v-model="editGroup"
            size="small"
            filterable
            allow-create
            default-first-option
            clearable
            placeholder="未分组"
            style="flex: 1"
          >
            <el-option v-for="g in settings.shortcutGroups" :key="g" :label="g" :value="g" />
          </el-select>
        </div>
      </div>
      <template #footer>
        <el-button size="small" @click="editVisible = false">取消</el-button>
        <el-button size="small" type="primary" @click="saveEditSc">保存</el-button>
      </template>
    </el-dialog>
  </div>
</template>

<style scoped lang="scss">
.workspace {
  display: flex;
  flex-direction: column;
  width: 100%;
  height: 100%;
  overflow: hidden;
}
.tab-bar {
  display: flex;
  align-items: center;
  height: 38px;
  background: var(--el-bg-color-overlay);
  border-bottom: 1px solid var(--el-border-color-lighter);
  padding: 0 8px;
  flex-shrink: 0;
}
/* 本地终端按钮：tab 栏右侧常驻（方形描边图标按钮，悬停主色化）。 */
.local-term-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 26px;
  height: 26px;
  padding: 0;
  margin-left: 6px;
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
.term-toolbar {
  display: flex;
  align-items: center;
  gap: 2px;
  padding: 0 6px 0 8px;
  border-left: 1px solid var(--el-border-color-lighter);
  margin-left: 4px;
  flex-shrink: 0;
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
.workspace-body {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: row;
  overflow: hidden;
}
.panes {
  flex: 1;
  min-width: 0;
  position: relative;
  background: var(--el-bg-color-page);
}
/* 拖拽落点覆盖层：半透明高亮来源页签将落入的一半 + 虚线边界 + 居中提示 */
.split-drop-overlay {
  position: absolute;
  z-index: 40;
  display: flex;
  align-items: center;
  justify-content: center;
  border: 1px dashed var(--el-color-primary-light-5);
  border-radius: var(--app-radius-sm);
  pointer-events: none;
  box-sizing: border-box;
}
/* 真正的半透明主色填充（Element 的 light-9 是不透明浅色，无法透出终端内容） */
.split-drop-tint {
  position: absolute;
  inset: 0;
  border-radius: inherit;
  background: var(--el-color-primary);
  opacity: 0.12;
}
.split-drop-pill {
  position: relative;
  z-index: 1;
  padding: 6px 12px;
  border: 1px solid var(--el-color-primary-light-5);
  border-radius: 999px;
  background: var(--el-bg-color-overlay);
  box-shadow: var(--app-shadow-2);
  color: var(--el-text-color-primary);
  font-size: 11.5px;
  white-space: nowrap;
}
/* 拖拽过程提示：底部居中的操作说明 */
.tab-drag-hint {
  position: absolute;
  left: 50%;
  bottom: 14px;
  transform: translateX(-50%);
  z-index: 45;
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 6px 14px;
  border: 1px solid var(--el-color-primary-light-5);
  border-radius: 999px;
  background: var(--el-bg-color-overlay);
  box-shadow: var(--app-shadow-2);
  color: var(--el-text-color-regular);
  font-size: 11.5px;
  white-space: nowrap;
  pointer-events: none;
}
.tab-drag-hint .el-icon {
  color: var(--el-color-primary);
  font-size: 13px;
}
/* 监控页签容器：撑满面板并可滚动（面板本身是内容高度布局，
   矮窗口/多指标时需要滚动而不是被裁切） */
.monitor-pane {
  height: 100%;
  overflow-y: auto;
  padding: 16px 20px 28px;
  box-sizing: border-box;
}

/* --- 终端底部快捷命令栏：收起时单行 = 分组标签 | 命令按钮 | ＋ | 展开 --- */
.shortcut-bar {
  display: flex;
  align-items: center;
  background: var(--el-bg-color-overlay);
  border-top: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
/* 展开：允许换行——命令按钮（flex-basis 100%）移到 ＋ / 收起 之后独占整行 */
.shortcut-bar.expanded {
  flex-wrap: wrap;
}
.sc-tabs {
  display: flex;
  align-items: center;
  gap: 2px;
  padding-left: 10px;
  /* 与命令按钮同行：空间紧张时收缩并在内部横向滚动（不显示滚动条） */
  flex: 0 1 auto;
  min-width: 0;
  overflow-x: auto;
  scrollbar-width: none;
}
.sc-tabs::-webkit-scrollbar {
  display: none;
}
/* 「添加快捷命令」按钮：margin-left:auto 靠到行尾——收起时命令按钮占满
   剩余空间无空隙，展开时与「收起」一起停靠首行右侧 */
.sc-add {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 22px;
  height: 22px;
  margin-left: auto;
  border: 1px dashed var(--el-border-color);
  border-radius: var(--app-radius-sm);
  background: transparent;
  color: var(--el-text-color-secondary);
  font-size: 14px;
  line-height: 1;
  cursor: pointer;
  flex-shrink: 0;
  transition: border-color 0.15s ease, color 0.15s ease, background-color 0.15s ease;
}
.sc-add:hover {
  border-color: var(--el-color-primary);
  color: var(--el-color-primary);
  background: var(--el-color-primary-light-9);
}
.sc-tab {
  padding: 3px 10px;
  border: none;
  border-bottom: 2px solid transparent;
  background: transparent;
  color: var(--el-text-color-secondary);
  font-size: 12px;
  cursor: pointer;
  white-space: nowrap;
  flex-shrink: 0;
  transition: color 0.15s ease, border-bottom-color 0.15s ease;
}
.sc-tab:hover {
  color: var(--el-color-primary);
}
.sc-tab.active {
  color: var(--el-color-primary);
  border-bottom-color: var(--el-color-primary);
  font-weight: 500;
}
/* 命令按钮区：收起时占满分组标签右侧的剩余宽度，单行超出隐藏 */
.sc-buttons {
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 6px 10px;
  flex: 1 1 0;
  min-width: 0;
  flex-wrap: nowrap;
  overflow: hidden;
}
/* 展开：order 后移（排到 ＋ / 收起 之后）+ 占满整行 → 换到第二行，
   与首行之间用上边线分隔（对应旧版分组行的 border-bottom 位置） */
.shortcut-bar.expanded .sc-buttons {
  order: 5;
  flex: 0 0 100%;
  flex-wrap: wrap;
  overflow: visible;
  border-top: 1px solid var(--el-border-color-lighter);
}
.sc-toggle {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  margin: 0 8px 0 2px;
  padding: 3px 8px;
  border: none;
  border-radius: var(--app-radius-xs);
  background: transparent;
  color: var(--el-text-color-secondary);
  font-size: 12px;
  cursor: pointer;
  white-space: nowrap;
  flex-shrink: 0;
  transition: color 0.15s ease, background-color 0.15s ease;
}
.sc-toggle:hover {
  color: var(--el-color-primary);
  background: var(--el-fill-color);
}
.sc-empty {
  font-size: 12px;
  color: var(--el-text-color-placeholder);
}
.sc-btn {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 3px 10px;
  border: 1px solid var(--el-border-color-lighter);
  border-radius: var(--app-radius-sm);
  background: var(--el-fill-color-blank);
  color: var(--el-text-color-regular);
  font-size: 12px;
  cursor: pointer;
  white-space: nowrap;
  transition: border-color 0.15s ease, color 0.15s ease, background-color 0.15s ease, transform 0.1s ease;
}
.sc-btn:hover {
  border-color: var(--el-color-primary-light-5);
  color: var(--el-color-primary);
  background: var(--el-color-primary-light-9);
}
.sc-btn:active {
  transform: translateY(1px);
}
.sc-label {
  font-family: var(--app-font-mono);
}
.sc-key {
  font-size: 10px;
  padding: 1px 4px;
  border-radius: var(--app-radius-xs);
  background: var(--el-fill-color-dark);
  color: var(--el-text-color-secondary);
  font-family: var(--app-font-mono);
}

/* --- 添加命令弹窗 --- */
.sc-add-form {
  display: flex;
  flex-direction: column;
  gap: 10px;
}
.sc-add-field {
  display: flex;
  align-items: center;
  gap: 8px;
}
.sc-add-label {
  flex-shrink: 0;
  width: 34px;
  font-size: 12px;
  color: var(--el-text-color-secondary);
  text-align: right;
}
.sc-add-actions {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
  margin-top: 2px;
}

/* --- 快捷命令右键菜单（fixed 浮层，视觉对齐 TabBar 的 .tab-menu） --- */
.sc-menu {
  position: fixed;
  min-width: 96px;
  background: var(--el-bg-color-overlay);
  border: 1px solid var(--el-border-color-lighter);
  border-radius: var(--app-radius-md);
  box-shadow: var(--app-shadow-2);
  padding: 4px;
  /* 与 TabBar 菜单同层级（高于 el-dialog 遮罩，低于确认弹窗场景不存在——
     菜单在弹窗打开前已关闭）。 */
  z-index: 3000;
}
.sc-menu-item {
  padding: 6px 10px;
  border-radius: var(--app-radius-xs);
  font-size: 13px;
  color: var(--el-text-color-primary);
  cursor: pointer;
  transition: background-color 0.12s ease, color 0.12s ease;
}
.sc-menu-item:hover {
  background: var(--el-color-primary-light-9);
  color: var(--el-color-primary);
}
</style>
