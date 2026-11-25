<!--
  FileTreePanel — 终端页「文件树」页签的内容（与服务器监控同类：自建连接、无终端实例）。

  左侧是该会话（SSH）远程主机的目录树，展开目录时才列其中的内容（懒加载）；
  点击文件在右侧显示内容。**只读**：不提供编辑 / 删除 / 上传，传输类操作走「文件」页。

  连接生命周期归本组件：挂载时按会话配置单独开一条 SFTP 连接（与终端连接
  相互独立），卸载（关闭页签）时断开。页签切到后台时保持挂载（Workspace 用
  v-show），连接不断；把页签拖到别的窗口时本组件卸载，在新窗口重新挂载并重连。
-->
<script setup lang="ts">
import { nextTick, onBeforeUnmount, onMounted, ref } from "vue";
import { ElMessage } from "element-plus";
import type { TreeInstance } from "element-plus";
import EmptyState from "@/components/EmptyState.vue";
import { openSftpForSession } from "@/api/session";
import { sftpClose, sftpList, sftpPwd, sftpRead } from "@/api/sftp";
import type { FileEntry } from "@/api/types";
import { errorMessage } from "@/utils/error";
import { formatSize } from "@/utils/format";

const props = defineProps<{ sessionConfigId: string }>();

/** 预览最多读取的字节数：日志、配置文件一般远小于此；更大的文件只看开头。 */
const PREVIEW_MAX_BYTES = 256 * 1024;

/** 目录树节点数据（path 同时是 el-tree 的 node-key）。 */
interface FileNode {
  path: string;
  label: string;
  isDir: boolean;
  /** 目录不是叶子（懒加载子项）；文件是叶子。 */
  isLeaf: boolean;
  size?: number;
  modified?: string | null;
  /** 占位节点（空目录 / 加载失败）：没有对应的远端文件，不参与导航。 */
  placeholder?: "empty" | "error";
  /** 占位节点所属的目录（重试加载用）。 */
  dir?: string;
}

const sftpId = ref<string | null>(null);
const connecting = ref(false);
const connectError = ref<string | null>(null);
/**
 * 连接就绪、可以渲染目录树。必须等家目录解析完再置位：树的根层（家目录、/）
 * 在 el-tree 挂载的那一刻就确定，连接建立到 sftpPwd 返回之间有一个网络往返，
 * 提前渲染会让根层只剩 /。
 */
const ready = ref(false);
/** 登录用户家目录（绝对路径）。树的两个根：家目录与 /。 */
const homeDir = ref("/");
/** 递增它让 el-tree 重新挂载（整棵树重载）。 */
const treeKey = ref(0);
const treeRef = ref<TreeInstance | null>(null);
/** 当前点中的节点（目录或文件），工具栏显示它的路径。 */
const selected = ref<FileNode | null>(null);

// --- 文件预览状态 ----------------------------------------------------------
const file = ref<FileNode | null>(null);
const fileLoading = ref(false);
const fileError = ref<string | null>(null);
const content = ref("");
const fileSize = ref(0);
const truncated = ref(false);
const binary = ref(false);
const wrap = ref(false);
/** 读取序号：用户连续点开多个文件时，只采用最后一次请求的结果。 */
let readSeq = 0;

/** 组件已卸载：挂载后才建立好的连接必须立刻关掉，否则连接泄漏。 */
let disposed = false;

const treeProps = { label: "label", isLeaf: "isLeaf" };

/** 拼接绝对路径（根目录下不产生双斜杠）。 */
function joinPath(dir: string, name: string): string {
  return dir === "/" ? `/${name}` : `${dir.replace(/\/+$/, "")}/${name}`;
}

/** 上级目录（根目录的上级仍是根目录）。 */
function parentPath(path: string): string {
  const i = path.lastIndexOf("/");
  return i <= 0 ? "/" : path.slice(0, i);
}

/** 列出目录并转成树节点：目录在前，名称按不区分大小写的自然序排列。 */
async function listChildren(dir: string): Promise<FileNode[]> {
  if (!sftpId.value) throw new Error("SFTP 未连接");
  const entries: FileEntry[] = await sftpList(sftpId.value, dir);
  return entries
    .map<FileNode>((e) => ({
      path: joinPath(dir, e.name),
      label: e.name,
      isDir: e.isDir,
      isLeaf: !e.isDir,
      size: e.isDir ? undefined : e.size,
      modified: e.modified,
    }))
    .sort(
      (a, b) =>
        Number(b.isDir) - Number(a.isDir) ||
        a.label.localeCompare(b.label, undefined, { numeric: true, sensitivity: "base" }),
    );
}

/** 目录下的占位节点（空目录 / 加载失败）。path 用不可能出现在真实路径里的前缀，保证 node-key 唯一。 */
function placeholderNode(dir: string, kind: "empty" | "error", label: string): FileNode {
  return { path: `!:${kind}:${dir}`, label, isDir: false, isLeaf: true, placeholder: kind, dir };
}

/**
 * el-tree 懒加载入口。根层放两个固定节点（家目录、/）；其余节点列对应目录。
 * 列目录失败时用一个占位节点把原因显示在树里，而不是走 reject——el-tree 对
 * reject 只打一条 warn，用户看不到为什么打不开；点该节点或「刷新」可重试。
 */
async function loadNode(
  node: { level: number; data: FileNode },
  resolve: (data: FileNode[]) => void,
): Promise<void> {
  if (node.level === 0) {
    const home: FileNode = { path: homeDir.value, label: homeDir.value, isDir: true, isLeaf: false };
    resolve(homeDir.value === "/" ? [home] : [home, { path: "/", label: "/", isDir: true, isLeaf: false }]);
    return;
  }
  if (!node.data.isDir) {
    resolve([]);
    return;
  }
  try {
    const children = await listChildren(node.data.path);
    resolve(
      children.length > 0 ? children : [placeholderNode(node.data.path, "empty", "（空目录）")],
    );
  } catch (e) {
    resolve([placeholderNode(node.data.path, "error", "（加载失败，点击重试）")]);
    console.error(`列目录失败 ${node.data.path}:`, e);
  }
}

// --- 连接 ------------------------------------------------------------------
async function connect() {
  connecting.value = true;
  connectError.value = null;
  ready.value = false;
  try {
    const id = await openSftpForSession(props.sessionConfigId);
    if (disposed) {
      // 用户在连接期间关掉了页签：这条连接已经没人用，立刻断开。
      void sftpClose(id).catch(() => {});
      return;
    }
    let home = "/";
    try {
      home = (await sftpPwd(id)) || "/"; // 取不到家目录就只展示根目录
    } catch {
      /* home 保持 "/" */
    }
    if (disposed) {
      void sftpClose(id).catch(() => {});
      return;
    }
    homeDir.value = home;
    sftpId.value = id;
    ready.value = true;
    // 进来就展开家目录，第一眼能看到文件。
    await nextTick();
    if (disposed || homeDir.value === "/") return;
    treeRef.value?.getNode(homeDir.value)?.expand();
  } catch (e) {
    if (!disposed) connectError.value = errorMessage(e);
  } finally {
    if (!disposed) connecting.value = false;
  }
}

/** 重新列某个已加载目录的内容（刷新 / 加载失败后重试）。 */
async function refreshDir(dir: string) {
  if (!sftpId.value || !treeRef.value) return;
  let children: FileNode[];
  try {
    children = await listChildren(dir);
  } catch (e) {
    ElMessage.error(`刷新 ${dir} 失败：${errorMessage(e)}`);
    return;
  }
  if (treeRef.value.getNode(dir)) {
    treeRef.value.updateKeyChildren(
      dir,
      children.length > 0 ? children : [placeholderNode(dir, "empty", "（空目录）")],
    );
  }
}

/**
 * 重新连接：断开当前 SFTP 会话后重新建连、重载目录树。
 * 连接被服务器按空闲超时断开后，所有操作都会一直报错，刷新解决不了——只能重连。
 */
async function reconnect() {
  if (connecting.value) return;
  const old = sftpId.value;
  sftpId.value = null;
  ready.value = false;
  connectError.value = null;
  selected.value = null;
  // 已显示的文件内容属于旧连接的目录树：一并清掉，避免用户对着过期内容。
  file.value = null;
  content.value = "";
  readSeq++;
  if (old) void sftpClose(old).catch(() => {});
  await connect();
}

/** 工具栏「刷新」：选中目录刷它自己，选中文件刷它所在目录，没选中则重载整棵树。 */
async function refreshTree() {
  if (!sftpId.value) return;
  const sel = selected.value;
  if (!sel || sel.placeholder) {
    treeKey.value++;
    await nextTick();
    if (homeDir.value !== "/") treeRef.value?.getNode(homeDir.value)?.expand();
    return;
  }
  await refreshDir(sel.isDir ? sel.path : parentPath(sel.path));
}

// --- 点击 / 预览 -----------------------------------------------------------
function onNodeClick(data: FileNode) {
  selected.value = data;
  if (data.placeholder) {
    // 空目录无事可做；加载失败的目录点一下即重试。
    if (data.placeholder === "error" && data.dir) void refreshDir(data.dir);
    return;
  }
  if (data.isDir) {
    const node = treeRef.value?.getNode(data.path);
    if (node) {
      if (node.expanded) node.collapse();
      else node.expand();
    }
    return;
  }
  void openFile(data);
}

/** 读取并显示文件开头部分。 */
async function openFile(target: FileNode) {
  if (!sftpId.value) return;
  const seq = ++readSeq;
  file.value = target;
  fileLoading.value = true;
  fileError.value = null;
  content.value = "";
  binary.value = false;
  truncated.value = false;
  fileSize.value = target.size ?? 0;
  try {
    const res = await sftpRead(sftpId.value, target.path, PREVIEW_MAX_BYTES);
    if (seq !== readSeq) return; // 用户已点开别的文件
    content.value = res.content;
    fileSize.value = res.size;
    truncated.value = res.truncated;
    binary.value = res.binary;
  } catch (e) {
    if (seq !== readSeq) return;
    fileError.value = errorMessage(e);
  } finally {
    if (seq === readSeq) fileLoading.value = false;
  }
}

async function copyContent() {
  if (!content.value) return;
  try {
    await navigator.clipboard?.writeText(content.value);
    ElMessage.success("已复制");
  } catch {
    ElMessage.warning("复制失败（剪贴板未授权）");
  }
}

onMounted(() => void connect());
onBeforeUnmount(() => {
  disposed = true;
  if (sftpId.value) void sftpClose(sftpId.value).catch(() => {});
});
</script>

<template>
  <div class="file-tree-panel">
    <!-- 连接失败：不渲染树，直接给出原因和重试 -->
    <EmptyState
      v-if="connectError"
      icon="Warning"
      size="lg"
      title="无法连接服务器"
      :description="connectError"
    >
      <el-button type="primary" plain :icon="'Refresh'" @click="connect">重试</el-button>
    </EmptyState>

    <template v-else>
      <div class="ft-toolbar">
        <el-input
          :model-value="selected?.path ?? ''"
          readonly
          placeholder="点击左侧的文件或目录，这里显示它的路径"
          class="ft-path"
        />
        <el-tooltip content="重新连接（连接被服务器断开、操作一直报错时用）" placement="bottom">
          <el-button :icon="'RefreshRight'" :disabled="connecting" @click="reconnect" />
        </el-tooltip>
        <el-tooltip content="刷新当前目录（未选中时刷新整棵树）" placement="bottom">
          <el-button :icon="'Refresh'" :disabled="!sftpId || connecting" @click="refreshTree" />
        </el-tooltip>
      </div>

      <div v-loading="connecting" class="ft-body">
        <div class="ft-tree">
          <el-tree
            v-if="ready"
            :key="treeKey"
            ref="treeRef"
            lazy
            :props="treeProps"
            :load="loadNode"
            node-key="path"
            :expand-on-click-node="false"
            highlight-current
            @node-click="onNodeClick"
          >
            <template #default="{ data }">
              <el-icon class="ft-node-icon" :class="{ dir: data.isDir }">
                <component :is="data.isDir ? 'Folder' : 'Document'" />
              </el-icon>
              <span class="ft-node-label" :class="{ placeholder: data.placeholder }" :title="data.path">
                {{ data.label }}
              </span>
            </template>
          </el-tree>
        </div>

        <div class="ft-viewer">
          <template v-if="file">
            <div class="ft-viewer-head">
              <span class="ft-viewer-path" :title="file.path">{{ file.path }}</span>
              <span class="ft-viewer-meta">
                {{ formatSize(fileSize) }}
                <template v-if="file.modified"> · {{ file.modified }}</template>
              </span>
              <el-switch
                v-model="wrap"
                size="small"
                active-text="自动换行"
                :disabled="binary || !content"
                class="ft-wrap"
              />
              <el-button
                link
                size="small"
                class="ft-copy"
                :icon="'CopyDocument'"
                :disabled="binary || !content"
                @click="copyContent"
              >
                复制
              </el-button>
            </div>
            <div v-loading="fileLoading" class="ft-viewer-body">
              <EmptyState v-if="fileError" icon="Warning" title="读取失败" :description="fileError">
                <el-button plain :icon="'Refresh'" @click="openFile(file)">重试</el-button>
              </EmptyState>
              <EmptyState
                v-else-if="binary"
                icon="Document"
                title="二进制文件，无法预览"
                :description="`文件大小 ${formatSize(fileSize)}`"
              />
              <template v-else>
                <!-- 截断提示条与正文同时显示，不能和下面的 v-if 链互斥 -->
                <el-alert
                  v-if="truncated"
                  type="info"
                  :closable="false"
                  show-icon
                  class="ft-truncated"
                  :title="`文件较大，仅显示开头 ${formatSize(PREVIEW_MAX_BYTES)}（共 ${formatSize(fileSize)}）`"
                />
                <EmptyState v-if="!fileLoading && content === ''" size="sm" title="空文件" />
                <pre v-else class="ft-pre" :class="{ wrap }">{{ content }}</pre>
              </template>
            </div>
          </template>
          <EmptyState
            v-else
            icon="Document"
            size="lg"
            title="选择左侧文件查看内容"
            description="目录在展开时才读取其中的内容。这里只读，编辑或传输文件请使用「文件」页"
          />
        </div>
      </div>
    </template>
  </div>
</template>

<style scoped lang="scss">
.file-tree-panel {
  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
  background: var(--el-bg-color);
}

/* 工具栏：当前路径 + 刷新 */
.ft-toolbar {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 8px 12px;
  border-bottom: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.ft-path :deep(.el-input__inner) {
  font-family: var(--app-font-mono);
  font-size: 12px;
}

.ft-body {
  flex: 1;
  min-height: 0;
  display: flex;
}

/* 左：目录树 */
.ft-tree {
  width: 280px;
  flex-shrink: 0;
  overflow: auto;
  padding: 6px 4px 12px;
  border-right: 1px solid var(--el-border-color-lighter);
  background: var(--el-bg-color-overlay);
}
.ft-tree :deep(.el-tree) {
  background: transparent;
  --el-tree-node-content-height: 26px;
  --el-tree-node-hover-bg-color: var(--el-fill-color-light);
}
.ft-tree :deep(.el-tree-node.is-current > .el-tree-node__content) {
  background: var(--el-color-primary-light-9);
}
.ft-node-icon {
  margin-right: 5px;
  font-size: 14px;
  color: var(--el-text-color-placeholder);
  flex-shrink: 0;
}
.ft-node-icon.dir {
  color: var(--el-color-primary);
}
.ft-node-label {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 13px;
}
.ft-node-label.placeholder {
  color: var(--el-text-color-placeholder);
  font-size: 12px;
}

/* 右：文件内容 */
.ft-viewer {
  flex: 1;
  min-width: 0;
  min-height: 0;
  display: flex;
  flex-direction: column;
}
.ft-viewer-head {
  display: flex;
  align-items: center;
  gap: 12px;
  min-height: 38px;
  padding: 4px 12px;
  border-bottom: 1px solid var(--el-border-color-lighter);
  flex-shrink: 0;
}
.ft-viewer-path {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-family: var(--app-font-mono);
  font-size: 12px;
  color: var(--el-text-color-primary);
}
/* 窄窗口（内容区可窄到约 280px）时优先保证右侧开关与按钮可见：大小/时间可收缩省略 */
.ft-viewer-meta {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.ft-wrap,
.ft-copy {
  flex-shrink: 0;
}
.ft-viewer-body {
  flex: 1;
  min-height: 0;
  overflow: auto;
}
.ft-truncated {
  border-radius: 0;
}
.ft-pre {
  margin: 0;
  padding: 10px 14px 18px;
  font-family: var(--app-font-mono);
  font-size: 12.5px;
  line-height: 1.65;
  tab-size: 4;
  color: var(--el-text-color-primary);
  white-space: pre;
}
.ft-pre.wrap {
  white-space: pre-wrap;
  word-break: break-all;
}
</style>
