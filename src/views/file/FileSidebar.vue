<!--
  FileSidebar.vue — 文件页左侧的目标树。

  两类连接目标并列成一棵树（交互镜像 SessionSidebar / DesktopSidebar）：
  - 「SSH 会话」：沿用终端页的会话分组，只列支持 SFTP 的 SSH 会话；
  - 「文件存储」：文件账号，按协议（S3 / FTP / FTPS / SMB / NFS）分组。

  单击目标节点即连接，在右侧打开（或激活）一个传输标签页；已打开的目标用
  状态点标识。连接动作 emit 给 FileExplorerView（标签与连接在 fileTabs store）。
  账号的新建 / 编辑 / 删除也由视图处理。
-->
<script setup lang="ts">
import { computed, nextTick, ref, watch } from "vue";
import type { TreeInstance } from "element-plus";
import { useSessionsStore, type TreeNode } from "@/stores/sessions";
import type { Session } from "@/api/types";
import { useFileAccountsStore } from "@/stores/fileAccounts";
import { fileTargetKey, useFileTabsStore, type FileTabStatus, type FileTargetKind } from "@/stores/fileTabs";
import {
  fileAccountDetail,
  fileBackendLabel,
  type FileAccount,
  type FileBackendKind,
} from "@/api/fileBackend";
import StatusDot from "@/components/StatusDot.vue";

const props = defineProps<{
  /**
   * 两类目标是否都已尝试加载完（失败也算，由父级在加载结束后置位）。为 false
   * 时不建树：el-tree 的展开状态只在建树时套用一次，数据后到的话新增节点会是
   * 收起状态；加载期间也不闪一下「还没有目标」的空状态。
   */
  ready: boolean;
}>();

const emit = defineEmits<{
  (e: "open", kind: FileTargetKind, id: string): void;
  (e: "new"): void;
  (e: "edit", a: FileAccount): void;
  (e: "remove", a: FileAccount): void;
  (e: "collapse"): void;
}>();

const sessionsStore = useSessionsStore();
const accountsStore = useFileAccountsStore();
const fileTabs = useFileTabsStore();

// ---------------------------------------------------------------------------
// 树数据
// ---------------------------------------------------------------------------
type FileNodeType = "category" | "group" | "session" | "account";

interface FileTreeNode {
  type: FileNodeType;
  /** 节点键带类型前缀：会话 / 分组 / 账号的 id 来自不同的表，直接混用可能撞键。 */
  id: string;
  label: string;
  /** 会话 / 账号 / 协议原始数据；分组与分类节点没有。 */
  raw?: Session | FileAccount | FileBackendKind;
  children?: FileTreeNode[];
}

const CATEGORY_SSH = "cat:ssh";
const CATEGORY_STORE = "cat:store";

/** 可作 SFTP 目标的 SSH 会话（Telnet 不支持 SFTP，RDP/VNC 不是终端会话）。 */
function isSftpSession(s: Session): boolean {
  return !s.protocol || s.protocol === "ssh";
}

/**
 * 终端页的会话树裁剪成「只含 SSH 会话」：去掉其它协议的会话，以及裁完为空的
 * 分组（组里只有 Telnet 会话时整个组与文件传输无关）。
 */
function pruneSshNodes(nodes: TreeNode[]): TreeNode[] {
  const out: TreeNode[] = [];
  for (const n of nodes) {
    if (n.type === "session") {
      if (isSftpSession(n.raw as Session)) out.push(n);
    } else {
      const children = pruneSshNodes(n.children ?? []);
      if (children.length) out.push({ ...n, children });
    }
  }
  return out;
}

function toSshNodes(nodes: TreeNode[]): FileTreeNode[] {
  return nodes.map((n) =>
    n.type === "session"
      ? { type: "session", id: `s:${n.id}`, label: n.label, raw: n.raw as Session }
      : {
          type: "group",
          id: `g:${n.id}`,
          label: n.label,
          children: toSshNodes(n.children ?? []),
        },
  );
}

/** 文件账号按协议分组；只列有账号的协议，顺序固定。 */
function storeNodes(): FileTreeNode[] {
  const kinds: FileBackendKind[] = ["s3", "ftp", "ftps", "smb", "nfs"];
  return kinds
    .map((kind) => ({
      type: "group" as const,
      id: `k:${kind}`,
      label: fileBackendLabel(kind),
      raw: kind,
      children: accountsStore.accounts
        .filter((a) => a.kind === kind)
        .map((a) => ({ type: "account" as const, id: `a:${a.id}`, label: a.name, raw: a })),
    }))
    .filter((g) => g.children.length > 0);
}

const treeData = computed<FileTreeNode[]>(() => {
  const out: FileTreeNode[] = [];
  const ssh = toSshNodes(pruneSshNodes(sessionsStore.tree));
  if (ssh.length) out.push({ type: "category", id: CATEGORY_SSH, label: "SSH 会话", children: ssh });
  const store = storeNodes();
  if (store.length) {
    out.push({ type: "category", id: CATEGORY_STORE, label: "文件存储", children: store });
  }
  return out;
});

const treeReady = computed(() => props.ready);
const isEmpty = computed(() => treeData.value.length === 0);

// ---------------------------------------------------------------------------
// 搜索 / 展开
// ---------------------------------------------------------------------------
const filter = ref("");
const filterText = computed(() => filter.value.trim().toLowerCase());
const treeRef = ref<TreeInstance | null>(null);
const treeProps = { label: "label", children: "children" };

// el-tree 通过 ref.filter 调用触发 filter-node-method。
watch(filterText, (v) => treeRef.value?.filter(v));

/** 节点除名称外还能被搜到的信息（会话的主机 / 账号的目标）。 */
function searchable(data: FileTreeNode): string {
  if (data.type === "session") {
    const s = data.raw as Session;
    return `${s.host} ${s.username}`;
  }
  if (data.type === "account") return fileAccountDetail(data.raw as FileAccount);
  return "";
}

function filterNode(value: string, data: FileTreeNode) {
  if (!value) return true;
  return (
    data.label.toLowerCase().includes(value) || searchable(data).toLowerCase().includes(value)
  );
}

/** 把标签按过滤关键词切成片段，用于匹配子串高亮（大小写不敏感）。 */
function highlightParts(label: string): { text: string; hit: boolean }[] {
  const kw = filterText.value;
  if (!kw) return [{ text: label, hit: false }];
  const parts: { text: string; hit: boolean }[] = [];
  const lower = label.toLowerCase();
  let i = 0;
  while (i < label.length) {
    const idx = lower.indexOf(kw, i);
    if (idx < 0) {
      parts.push({ text: label.slice(i), hit: false });
      break;
    }
    if (idx > i) parts.push({ text: label.slice(i, idx), hit: false });
    parts.push({ text: label.slice(idx, idx + kw.length), hit: true });
    i = idx + kw.length;
  }
  return parts;
}

// 分类与分组一律展开（展开后目标一目了然）。el-tree 在数据变化（数组换了实例）
// 时会整体重建节点：展开状态和搜索过滤都会丢。所以每次数据变化后都重新套用，
// 只保留用户**手动收起**的分组——重建后它们仍是收起的。
function collectBranchKeys(nodes: FileTreeNode[], out: string[] = []): string[] {
  for (const n of nodes) {
    // 含嵌套的会话子分组。
    if (n.children?.length) {
      out.push(n.id);
      collectBranchKeys(n.children, out);
    }
  }
  return out;
}
const branchKeys = computed(() => collectBranchKeys(treeData.value));
/** 用户手动收起的分组：数据刷新后不重新展开。 */
const collapsedKeys = new Set<string>();

// el-tree 只在用户点击箭头时发这两个事件；程序化的 expand / collapse 不发。
function onNodeCollapse(data: FileTreeNode) {
  collapsedKeys.add(data.id);
}
function onNodeExpand(data: FileTreeNode) {
  collapsedKeys.delete(data.id);
}

watch(
  [treeData, treeReady],
  async () => {
    if (!treeReady.value) return;
    // 等树挂载（v-if 由 treeReady 控制）后再取节点。
    await nextTick();
    for (const key of branchKeys.value) {
      if (!collapsedKeys.has(key)) treeRef.value?.getNode(key)?.expand();
    }
    // 重建后搜索过滤也丢了：搜索框里有内容时重新套用。
    if (filterText.value) treeRef.value?.filter(filterText.value);
  },
  { immediate: true },
);

// ---------------------------------------------------------------------------
// 节点状态 / 交互
// ---------------------------------------------------------------------------
/** 目标对应的标签状态；未打开为 null。 */
const tabStatusByKey = computed(() => {
  const m = new Map<string, FileTabStatus>();
  for (const t of fileTabs.tabs) m.set(t.targetKey, t.status);
  return m;
});

function targetOf(data: FileTreeNode): { kind: FileTargetKind; id: string } | null {
  if (data.type === "session") return { kind: "sftp", id: (data.raw as Session).id };
  if (data.type === "account") return { kind: "account", id: (data.raw as FileAccount).id };
  return null;
}

function statusOf(data: FileTreeNode): FileTabStatus | null {
  const target = targetOf(data);
  return target ? (tabStatusByKey.value.get(fileTargetKey(target.kind, target.id)) ?? null) : null;
}

function toneOf(status: FileTabStatus | null) {
  if (status === "connected") return "success" as const;
  if (status === "connecting") return "warning" as const;
  return "danger" as const;
}

/** 节点图标：分类 / 协议分组用文件夹与类别图标，目标用会话 / 文件图标。 */
function iconOf(data: FileTreeNode): string {
  switch (data.type) {
    case "category":
      return data.id === CATEGORY_SSH ? "Connection" : "Files";
    case "group":
      return "Folder";
    case "session":
      return "Monitor";
    default:
      return "Files";
  }
}

/** 节点悬浮提示：会话显示账号与主机，账号显示协议与目标。 */
function nodeTitle(data: FileTreeNode): string {
  if (data.type === "session") {
    const s = data.raw as Session;
    return `${s.username}@${s.host}:${s.port}`;
  }
  if (data.type === "account") {
    const a = data.raw as FileAccount;
    return `${fileBackendLabel(a.kind)} · ${fileAccountDetail(a)}`;
  }
  return data.label;
}

// 单击目标节点即连接（与终端页会话树一致）；分类 / 分组节点单击切换展开 / 折叠。
function onNodeClick(data: FileTreeNode) {
  const target = targetOf(data);
  if (target) {
    emit("open", target.kind, target.id);
    return;
  }
  // toggleExpand 未在 TreeInstance 类型中导出，用 getNode + expand/collapse 等价实现。
  const node = treeRef.value?.getNode(data.id);
  if (node) {
    // 与点击箭头一致：收起的分组在数据刷新后保持收起。
    if (node.expanded) {
      collapsedKeys.add(data.id);
      node.collapse();
    } else {
      collapsedKeys.delete(data.id);
      node.expand();
    }
  }
}

function onCommand(cmd: string, data: FileTreeNode) {
  if (data.type === "session") {
    if (cmd === "connect") emit("open", "sftp", (data.raw as Session).id);
    return;
  }
  if (data.type === "account") {
    const a = data.raw as FileAccount;
    if (cmd === "connect") emit("open", "account", a.id);
    else if (cmd === "edit") emit("edit", a);
    else if (cmd === "delete") emit("remove", a);
  }
}
</script>

<template>
  <aside class="file-sidebar">
    <!-- 顶部标题 + 操作 -->
    <header class="sidebar-header">
      <span class="title">文件</span>
      <div class="actions">
        <el-tooltip content="新建文件账号" placement="bottom">
          <el-button circle size="small" :icon="'Plus'" @click="emit('new')" />
        </el-tooltip>
        <el-tooltip content="收起目标树" placement="bottom">
          <el-button circle size="small" :icon="'DArrowLeft'" @click="emit('collapse')" />
        </el-tooltip>
      </div>
    </header>

    <!-- 搜索 -->
    <div class="search-wrap">
      <el-input
        v-model="filter"
        placeholder="搜索会话或文件账号"
        clearable
        :prefix-icon="'Search'"
        size="small"
      />
    </div>

    <!-- 目标树 -->
    <div class="tree-wrap">
      <el-tree
        v-if="treeReady && !isEmpty"
        ref="treeRef"
        :data="treeData"
        :props="treeProps"
        node-key="id"
        :filter-node-method="filterNode"
        :expand-on-click-node="false"
        :highlight-current="true"
        @node-click="onNodeClick"
        @node-collapse="onNodeCollapse"
        @node-expand="onNodeExpand"
      >
        <template #default="{ data }">
          <div class="tree-node" :class="{ 'is-group': data.type !== 'session' && data.type !== 'account' }">
            <span class="node-label" :title="nodeTitle(data)">
              <StatusDot
                v-if="statusOf(data)"
                :tone="toneOf(statusOf(data))"
                :size="7"
                :pulse="statusOf(data) === 'connecting'"
              />
              <el-icon class="node-icon"><component :is="iconOf(data)" /></el-icon>
              <span
                class="node-text"
                :style="
                  data.type === 'session' && (data.raw as Session).color
                    ? { borderLeftColor: String((data.raw as Session).color) }
                    : undefined
                "
              >
                <template v-for="(p, i) in highlightParts(data.label)" :key="i">
                  <mark v-if="p.hit" class="hl">{{ p.text }}</mark>
                  <template v-else>{{ p.text }}</template>
                </template>
              </span>
              <span v-if="data.type === 'account'" class="node-proto">
                {{ fileBackendLabel((data.raw as FileAccount).kind) }}
              </span>
            </span>

            <!-- 悬浮操作按钮（目标节点才有） -->
            <el-dropdown
              v-if="data.type === 'session' || data.type === 'account'"
              class="node-menu"
              size="small"
              trigger="click"
              placement="bottom-end"
              @command="(cmd: string) => onCommand(cmd, data)"
            >
              <!-- stop 必须放在触发元素上：放在 el-dropdown 上不会阻止事件冒泡到树节点 -->
              <el-icon class="node-menu-icon" @click.stop><MoreFilled /></el-icon>
              <template #dropdown>
                <el-dropdown-menu v-if="data.type === 'account'">
                  <el-dropdown-item command="connect" :icon="'Link'">连接</el-dropdown-item>
                  <el-dropdown-item command="edit" :icon="'Edit'">编辑</el-dropdown-item>
                  <el-dropdown-item command="delete" :icon="'Delete'" divided>
                    删除
                  </el-dropdown-item>
                </el-dropdown-menu>
                <el-dropdown-menu v-else>
                  <el-dropdown-item command="connect" :icon="'Link'">连接</el-dropdown-item>
                </el-dropdown-menu>
              </template>
            </el-dropdown>
          </div>
        </template>
      </el-tree>

      <!-- 空状态 -->
      <EmptyState
        v-else-if="treeReady"
        class="empty-state"
        icon="Connection"
        title="还没有可连接的目标"
        description="SSH 会话在终端页管理；文件账号点击右上角新建"
        size="sm"
      >
        <el-button type="primary" size="small" @click="emit('new')">新建文件账号</el-button>
      </EmptyState>
    </div>
  </aside>
</template>

<style scoped lang="scss">
.file-sidebar {
  display: flex;
  flex-direction: column;
  width: 240px;
  flex-shrink: 0;
  height: 100%;
  padding: 10px;
  background: var(--el-bg-color-overlay);
  border-right: 1px solid var(--el-border-color-light);
  box-sizing: border-box;
  user-select: none;
}

.sidebar-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 2px 4px 10px;
}

.title {
  font-size: 12px;
  font-weight: 600;
  color: var(--el-text-color-secondary);
  letter-spacing: 1px;
}

.actions {
  display: flex;
  gap: 4px;
}

.search-wrap {
  padding: 0 2px 10px;
}

/* 搜索高亮 */
.node-text mark.hl {
  background: var(--el-color-primary-light-5);
  color: var(--el-color-primary);
  border-radius: 2px;
  padding: 0;
}

.tree-wrap {
  flex: 1;
  overflow: auto;
  padding: 0 2px;
}

/* el-tree 节点高度统一 28px */
.tree-wrap :deep(.el-tree-node__content) {
  height: 28px;
}

.tree-wrap :deep(.el-tree-node__content:hover) {
  background: var(--el-fill-color-light);
}

.tree-wrap :deep(.el-tree-node.is-current > .el-tree-node__content) {
  background: var(--el-fill-color);
}

.tree-node {
  display: flex;
  align-items: center;
  justify-content: space-between;
  flex: 1;
  min-width: 0;
  height: 28px;
  padding-right: 4px;
}

.node-label {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
  font-size: 13px;
  color: var(--el-text-color-primary);
}

.node-icon {
  font-size: 14px;
  color: var(--el-text-color-secondary);
  flex-shrink: 0;
}

.is-group .node-icon {
  color: var(--el-color-primary);
}

.node-text {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

/* 协议小字（S3 / FTP…） */
.node-proto {
  font-size: 10px;
  color: var(--el-text-color-placeholder);
  flex-shrink: 0;
  transform: translateY(0.5px);
}

.node-menu {
  display: none;
  align-items: center;
  cursor: pointer;
  padding: 2px;
}

.tree-node:hover .node-menu,
.node-menu:focus-within {
  display: flex;
}

.node-menu-icon {
  font-size: 14px;
  color: var(--el-text-color-secondary);
  border-radius: var(--app-radius-xs);
}

.node-menu-icon:hover {
  color: var(--el-color-primary);
  background: var(--el-fill-color);
}

.empty-state {
  padding: 40px 16px;
}

/* 滚动条美化 */
.tree-wrap::-webkit-scrollbar {
  width: var(--app-scrollbar-thin);
}
.tree-wrap::-webkit-scrollbar-thumb {
  background: var(--el-border-color);
  border-radius: var(--app-radius-xs);
}
</style>
