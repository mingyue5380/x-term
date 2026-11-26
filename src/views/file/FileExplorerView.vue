<!--
  FileExplorerView.vue — 文件传输页（SFTP / FTP / FTPS / SMB / NFS / S3）

  左侧目标树（FileSidebar，可收起）+ 右侧多标签内容区：
  - 目标树的节点是连接目标：SSH 会话（走 SFTP）与文件账号（S3 / FTP / FTPS /
    SMB / NFS）。单击目标即连接，在右侧打开一个传输标签页；同一目标只开一个
    标签，再点直接切过去。
  - 每个标签页（FileTransferPane）是一条独立连接 + 本地 / 远端双栏，多个标签
    之间的连接与浏览位置互不影响。标签的增删与连接在 fileTabs store。

  本组件被 KeepAlive 缓存（见 MainLayout）：切到别的页面时标签与连接不中断，
  传输照常进行；页面销毁（如锁定保险库）时统一断开。

  传输入口都在标签页内：中间方向按钮 / 行内上传下载 / 面板间拖拽（HTML5 DnD）/
  OS 文件拖入（Tauri 原生 onDragDropEvent）。拖入事件是整个 webview 的，所以在
  这里统一监听，再分发给激活标签（上传到它的远端当前目录）。传输进度复用
  transfer:* 事件 + TransferQueue（事件由 MainLayout 统一写入 transferStore）。
-->
<script setup lang="ts">
import { computed, onActivated, onBeforeUnmount, onDeactivated, onMounted, ref } from "vue";
import { ElMessage, ElMessageBox } from "element-plus";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import type { UnlistenFn } from "@tauri-apps/api/event";

import { useFileTabsStore, type FileTab, type FileTargetKind } from "@/stores/fileTabs";
import { useFileAccountsStore } from "@/stores/fileAccounts";
import { useSessionsStore } from "@/stores/sessions";
import { useSettingsStore } from "@/stores/settings";
import { matchesCombo } from "@/utils/shortcut";
import type { FileAccount } from "@/api/fileBackend";
import TabBar, { type TabBarItem } from "@/components/TabBar.vue";
import EmptyState from "@/components/EmptyState.vue";
import FileSidebar from "@/views/file/FileSidebar.vue";
import FileTransferPane from "@/views/file/FileTransferPane.vue";
import FileAccountDialog from "@/views/file/FileAccountDialog.vue";
import TransferQueue from "@/views/file/TransferQueue.vue";

// KeepAlive 按 name 匹配缓存本组件（MainLayout），切走页面时已打开的传输标签与连接不中断。
defineOptions({ name: "FileExplorerView" });

const fileTabs = useFileTabsStore();
const accountsStore = useFileAccountsStore();
const sessionsStore = useSessionsStore();
const settings = useSettingsStore();

// ---------------------------------------------------------------------------
// 目标树 → 打开标签
// ---------------------------------------------------------------------------
/** 单击目标树节点：打开（或激活）该目标的传输标签页。 */
async function openTarget(kind: FileTargetKind, id: string) {
  try {
    await fileTabs.open(kind, id);
  } catch (e) {
    // 首次连接失败时占位标签已移除；重连失败则标签保留，错误同时显示在覆盖层上。
    ElMessage.error("连接失败: " + String(e));
  }
}

// ---------------------------------------------------------------------------
// 标签页交互（共享 TabBar 组件）
// ---------------------------------------------------------------------------
const active = computed(() =>
  fileTabs.tabs.find((t) => t.id === fileTabs.activeId),
);

/** 映射为 TabBar 的数据抽象。 */
const tabItems = computed<TabBarItem[]>(() =>
  fileTabs.tabs.map((t) => ({
    key: t.id,
    title: t.name,
    // 目标类型用图标区分：SSH 会话（SFTP）/ 文件账号。
    icon: t.target.kind === "sftp" ? "Connection" : "Files",
    connecting: t.status === "connecting",
    // 连接失败与主动断开同样按"已断开"处理：红点 + 右键菜单的「重新连接」。
    disconnected: t.status === "disconnected" || t.status === "error",
    disconnectable: t.status === "connected",
  })),
);

/** 有传输在进行时先确认：关闭 / 断开会中止它们。 */
async function confirmInterrupt(tabs: FileTab[], action: string): Promise<boolean> {
  const running = tabs.reduce((n, t) => n + t.activeTransfers, 0);
  if (!running) return true;
  try {
    await ElMessageBox.confirm(
      `有 ${running} 个传输正在进行，${action}会断开连接并中止它们。继续？`,
      "传输进行中",
      { type: "warning", confirmButtonText: "继续", cancelButtonText: "取消" },
    );
    return true;
  } catch {
    return false;
  }
}

async function requestClose(key: string) {
  const tab = fileTabs.tabs.find((t) => t.id === key);
  if (!tab) return;
  if (!(await confirmInterrupt([tab], "关闭标签页"))) return;
  await fileTabs.close(key);
}

async function requestCloseOthers(key: string) {
  const rest = fileTabs.tabs.filter((t) => t.id !== key);
  if (!rest.length) return;
  if (!(await confirmInterrupt(rest, "关闭其它标签页"))) return;
  await fileTabs.closeOthers(key);
}

async function requestCloseAll() {
  if (!fileTabs.tabs.length) return;
  if (!(await confirmInterrupt(fileTabs.tabs, "关闭全部标签页"))) return;
  await fileTabs.closeAll();
}

/** 断开连接（标签页保留，可重新连接）。 */
async function requestDisconnect(key: string) {
  const tab = fileTabs.tabs.find((t) => t.id === key);
  if (!tab) return;
  if (!(await confirmInterrupt([tab], "断开连接"))) return;
  await fileTabs.disconnect(key);
}

function onTabMenuCommand(cmd: string, key: string) {
  switch (cmd) {
    case "close":
      void requestClose(key);
      break;
    case "closeOthers":
      void requestCloseOthers(key);
      break;
    case "closeAll":
      void requestCloseAll();
      break;
    case "disconnect":
      void requestDisconnect(key);
      break;
    case "reconnect":
      // 失败信息写回标签，显示在该标签的覆盖层上。
      fileTabs.reconnect(key).catch(() => {});
      break;
  }
}

// ---------------------------------------------------------------------------
// 标签快捷键（与桌面页一致）：Ctrl+1~9 切换、closeTab 绑定（默认 Ctrl+W）关闭
// ---------------------------------------------------------------------------

/** 焦点在可编辑元素时不响应快捷键，避免与路径输入框 / 弹窗冲突。 */
function isEditableTarget(target: EventTarget | null): boolean {
  const el = target as HTMLElement | null;
  if (!el) return false;
  const tag = el.tagName;
  return tag === "INPUT" || tag === "TEXTAREA" || el.isContentEditable;
}

function onTabsKeydown(e: KeyboardEvent) {
  if (e.repeat) return;
  if (isEditableTarget(e.target)) return;
  // 关闭当前标签：跟随「设置 → 快捷键」的 closeTab 绑定，用户在设置中清除 /
  // 改绑后这里不再抢按键。
  const closeTabCombo = settings.getAppShortcut("closeTab");
  if (closeTabCombo && matchesCombo(e, closeTabCombo)) {
    if (!active.value) return;
    e.preventDefault();
    void requestClose(active.value.id);
    return;
  }
  // Ctrl+1~9：切换第 N 个标签。
  if ((e.ctrlKey || e.metaKey) && !e.altKey && /^[1-9]$/.test(e.key)) {
    const tab = fileTabs.tabs[Number(e.key) - 1];
    if (tab) {
      e.preventDefault();
      fileTabs.setActive(tab.id);
    }
  }
}

// ---------------------------------------------------------------------------
// OS 文件拖入（Tauri 原生 onDragDropEvent，拿 OS 文件真实路径）
// ---------------------------------------------------------------------------
const paneRefs = ref<InstanceType<typeof FileTransferPane>[]>([]);
const nativeDragOver = ref(false);

function activePane(): InstanceType<typeof FileTransferPane> | null {
  return paneRefs.value.find((p) => p.tab.id === fileTabs.activeId) ?? null;
}

let dragDropUnlisten: UnlistenFn | null = null;
/** 拖拽监听的注册代号：切走再切回、而前一次注册还没 resolve 时，用它丢弃过期的那次。 */
let dragDropGen = 0;

// 本组件被 KeepAlive 缓存：拖拽监听与标签快捷键只在页面激活期间注册，切到
// 别的页面后拖入文件不应上传（onActivated 在首次挂载时也会触发）。
onActivated(() => {
  window.addEventListener("keydown", onTabsKeydown);
  void registerDragDrop();
});

onDeactivated(releasePageListeners);
onBeforeUnmount(releasePageListeners);

async function registerDragDrop() {
  const gen = ++dragDropGen;
  // 落点在页面内即上传到激活标签的远端当前目录（高亮远端栏作提示）。
  try {
    const fn = await getCurrentWebview().onDragDropEvent((e) => {
      if (e.payload.type === "enter" || e.payload.type === "over") {
        nativeDragOver.value = true;
        return;
      }
      nativeDragOver.value = false;
      if (e.payload.type === "drop") {
        const paths = (e.payload.paths || []) as string[];
        if (paths.length) void activePane()?.uploadPaths(paths);
      }
    });
    // 等待注册期间页面已被切走：立即注销，避免留下第二个监听。
    if (gen !== dragDropGen) fn();
    else dragDropUnlisten = fn;
  } catch (e) {
    console.error("拖拽事件注册失败:", e);
  }
}

function releasePageListeners() {
  window.removeEventListener("keydown", onTabsKeydown);
  // 让在途的注册在 resolve 后自行注销。
  dragDropGen += 1;
  if (dragDropUnlisten) {
    dragDropUnlisten();
    dragDropUnlisten = null;
  }
  nativeDragOver.value = false;
}

// ---------------------------------------------------------------------------
// 账号管理
// ---------------------------------------------------------------------------
const accountDialogVisible = ref(false);
const editingAccount = ref<FileAccount | null>(null);

function openNewAccount() {
  editingAccount.value = null;
  accountDialogVisible.value = true;
}

function openEditAccount(a: FileAccount) {
  editingAccount.value = a;
  accountDialogVisible.value = true;
}

/** 账号弹窗保存后重新拉取列表（弹窗自己写后端），目标树随之更新。 */
async function onAccountSaved() {
  try {
    await accountsStore.load();
  } catch (e) {
    ElMessage.error("加载文件账号失败: " + String(e));
  }
}

async function removeAccount(a: FileAccount) {
  try {
    await ElMessageBox.confirm(`确认删除账号「${a.name}」？`, "删除账号", {
      type: "warning",
    });
  } catch {
    return;
  }
  try {
    await accountsStore.remove(a.id);
    // 已打开的传输标签一并关闭（连接由 close 内部断开）。
    await fileTabs.closeByTarget("account", a.id);
    ElMessage.success("已删除账号");
  } catch (e) {
    ElMessage.error("删除失败: " + String(e));
  }
}

// ---------------------------------------------------------------------------
// 生命周期
// ---------------------------------------------------------------------------
/**
 * 两类连接目标是否都已尝试加载完（失败也算）。目标树等它置位后再建：el-tree
 * 的展开状态只在建树时套用一次，而且一侧加载失败时另一侧仍要可用。
 */
const targetsReady = ref(false);

onMounted(async () => {
  // 两类连接目标并行加载，互不阻断（会话列表失败仍可用文件账号，反之亦然）。
  await Promise.allSettled([
    sessionsStore.loaded
      ? Promise.resolve()
      : sessionsStore.load().catch((e) => console.warn("加载会话列表失败:", e)),
    accountsStore.loaded
      ? Promise.resolve()
      : accountsStore.load().catch((e) => ElMessage.error("加载文件账号失败: " + String(e))),
  ]);
  targetsReady.value = true;
});

onBeforeUnmount(() => {
  // 页面销毁（如锁定保险库）时静默断开全部连接（SFTP 会话与后端连接不驻留泄漏）。
  void fileTabs.closeAll();
});
</script>

<template>
  <div class="file-explorer-view">
    <!-- 左侧：目标树（收起后展开按钮在标签栏最左） -->
    <FileSidebar
      v-if="!fileTabs.sidebarCollapsed"
      :ready="targetsReady"
      @open="openTarget"
      @new="openNewAccount"
      @edit="openEditAccount"
      @remove="removeAccount"
      @collapse="fileTabs.sidebarCollapsed = true"
    />

    <!-- 右侧：标签栏 + 内容区 + 传输队列 -->
    <div class="file-main">
      <div class="tab-bar">
        <el-tooltip v-if="fileTabs.sidebarCollapsed" content="展开目标树" placement="bottom">
          <el-button class="tool-btn" link @click="fileTabs.sidebarCollapsed = false">
            <el-icon><DArrowRight /></el-icon>
          </el-button>
        </el-tooltip>
        <TabBar
          :tabs="tabItems"
          :active-key="fileTabs.activeId"
          :empty-hint="
            fileTabs.sidebarCollapsed ? '展开左侧目标树，单击目标打开' : '单击左侧目标打开'
          "
          @select="(k) => fileTabs.setActive(k)"
          @close="(k) => void requestClose(k)"
          @move="(from, to, before) => fileTabs.moveTab(from, to, before)"
          @command="onTabMenuCommand"
        />
      </div>

      <div class="panes">
        <!-- 每个标签一份内容，v-show 切换：非激活标签保持挂载，连接与浏览位置不丢 -->
        <div
          v-for="tab in fileTabs.tabs"
          :key="tab.id"
          v-show="tab.id === fileTabs.activeId"
          class="pane"
        >
          <FileTransferPane
            ref="paneRefs"
            :tab="tab"
            :drag-over="nativeDragOver && tab.id === fileTabs.activeId"
            @close="requestClose(tab.id)"
            @disconnect="requestDisconnect(tab.id)"
          />
        </div>

        <!-- 空状态 -->
        <EmptyState
          v-if="!active"
          class="file-empty"
          icon="Files"
          title="从左侧目标树选择 SSH 会话或文件账号"
          description="SFTP、FTP/FTPS、SMB、NFS 与 S3 / 兼容存储的上传下载，可同时打开多个传输"
          size="lg"
        >
          <el-button
            v-if="fileTabs.sidebarCollapsed"
            type="primary"
            :icon="'DArrowRight'"
            @click="fileTabs.sidebarCollapsed = false"
          >
            展开目标树
          </el-button>
        </EmptyState>
      </div>

      <!-- 底部传输队列（所有标签共用） -->
      <TransferQueue />
    </div>

    <!-- 文件账号配置弹窗 -->
    <FileAccountDialog
      v-model:visible="accountDialogVisible"
      :account="editingAccount"
      @saved="onAccountSaved"
    />
  </div>
</template>

<style scoped lang="scss">
.file-explorer-view {
  display: flex;
  flex-direction: row;
  width: 100%;
  height: 100%;
  overflow: hidden;
  box-sizing: border-box;
}

.file-main {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
  overflow: hidden;
}

/* --- 标签栏 --- */
.tab-bar {
  display: flex;
  align-items: center;
  height: 34px;
  background: var(--el-bg-color-overlay);
  border-bottom: 1px solid var(--el-border-color-lighter);
  padding: 0 4px;
  flex-shrink: 0;
}

/* 目标树收起时的展开按钮 */
.tool-btn {
  padding: 4px;
  margin-right: 2px;
  color: var(--el-text-color-secondary);
  flex-shrink: 0;
}
.tool-btn:hover {
  color: var(--el-color-primary);
}

/* --- 内容区 --- */
.panes {
  flex: 1;
  min-height: 0;
  position: relative;
  background: var(--el-bg-color-page);
}
.pane {
  position: absolute;
  inset: 0;
}

/* --- 空状态 --- */
.file-empty {
  height: 100%;
}
</style>
