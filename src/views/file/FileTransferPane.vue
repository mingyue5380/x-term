<!--
  FileTransferPane.vue — 文件页单个传输标签的内容：本地栏 + 远端栏 + 中间传输按钮。

  连接由 fileTabs store 按标签建立（props.tab.connId 就绪即视为已连接），本组件
  只负责：连接就绪后进入远端根目录、两栏的目录操作、上传 / 下载（覆盖保护 +
  传输队列）、面板间拖拽（HTML5 DnD）。远端后端按标签的协议分发：
  - sftp：sftp_* API（Unix 绝对路径）；
  - 其余文件后端：file_* API（S3/SMB/NFS 为容器内相对路径，FTP/FTPS 为绝对路径）。

  OS 文件拖入由父级（FileExplorerView）统一监听，落到激活标签上时调用 uploadPaths。
-->
<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { ElMessage, ElMessageBox } from "element-plus";
import { readDir, mkdir, stat as fsStat } from "@tauri-apps/plugin-fs";
import { open as openFileDialog, save as saveFileDialog } from "@tauri-apps/plugin-dialog";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { homeDir, join, dirname, basename } from "@tauri-apps/api/path";

import { useFileTabsStore, type FileTab } from "@/stores/fileTabs";
import { useFileAccountsStore } from "@/stores/fileAccounts";
import { useTransferStore } from "@/stores/transfer";
import { uniquePathIn, usableDownloadDir } from "@/utils/downloadPath";
import type { FileEntry } from "@/api/types";
import {
  sftpList,
  sftpStat,
  sftpPwd,
  sftpMkdir,
  sftpRename,
  sftpRemove,
  sftpDownload,
  sftpUpload,
} from "@/api/sftp";
import {
  fileList,
  fileStat,
  filePwd,
  fileMkdir,
  fileRename,
  fileRemove,
  fileDownload,
  fileUpload,
  type FileAccount,
} from "@/api/fileBackend";
import FilePane from "@/views/file/FilePane.vue";
import { useFilePane, type UnifiedEntry } from "@/views/file/useFilePane";

const props = defineProps<{
  tab: FileTab;
  /** OS 文件正拖入页面：高亮远端栏作提示（父级只对激活标签传 true）。 */
  dragOver: boolean;
}>();

const emit = defineEmits<{
  /** 覆盖层的「关闭标签页」与远端栏的「断开」：确认逻辑在父级。 */
  (e: "close"): void;
  (e: "disconnect"): void;
}>();

const fileTabs = useFileTabsStore();
const accounts = useFileAccountsStore();
const transfer = useTransferStore();

// ---------------------------------------------------------------------------
// 连接状态（只读自标签）
// ---------------------------------------------------------------------------
const isSftp = computed(() => props.tab.protocol === "sftp");

/** 远端操作的连接句柄；未连接 / 连接中一律空串，调用方据此直接拒绝。 */
function backendId(): string {
  return props.tab.status === "connected" ? props.tab.connId : "";
}

/** S3 / SMB / NFS 用容器内相对路径；SFTP / FTP / FTPS 用绝对路径。 */
const usesRelativePaths = computed(() => {
  const k = props.tab.protocol;
  return k === "s3" || k === "smb" || k === "nfs";
});

/** 相对路径模式下列表根的显示名（S3 bucket / SMB 共享 / NFS 导出路径）。 */
const rootLabel = computed(() => {
  const { kind, id } = props.tab.target;
  return kind === "account" ? (accounts.accounts.find((a) => a.id === id)?.bucket ?? "") : "";
});

/** 文件账号连接的 PWD 取不到时的初始路径回退。 */
function initialRootFallback(account: FileAccount): string {
  if (account.kind === "ftp" || account.kind === "ftps") {
    return account.basePath || "/";
  }
  if (account.kind === "smb" || account.kind === "nfs") {
    return account.basePath.replace(/^[\\/]+|[\\/]+$/g, "").replace(/\\/g, "/");
  }
  return "";
}

// ---------------------------------------------------------------------------
// 双栏状态（useFilePane：列表/选中/排序/加载竞态防护）
// ---------------------------------------------------------------------------

// --- 本地栏（plugin-fs） ---
function loadLocal(path: string): Promise<UnifiedEntry[]> {
  return (async () => {
    const raw = await readDir(path);
    const items: UnifiedEntry[] = [];
    for (const e of raw) {
      if (e.name === "." || e.name === "..") continue;
      let size = 0;
      let modified: string | null = null;
      try {
        const full = await join(path, e.name);
        const info = await fsStat(full);
        size = info.size;
        modified = info.mtime ? new Date(info.mtime).toISOString() : null;
      } catch {
        // 无法 stat 的条目（权限等）用默认值。
      }
      items.push({ name: e.name, isDir: e.isDirectory, size, modified });
    }
    return items;
  })();
}

const localPane = useFilePane(loadLocal, {
  label: "本地",
  joinPath: (p, name) => join(p, name),
  parentOf: async (p) => {
    const parent = await dirname(p);
    return parent && parent !== p ? parent : null;
  },
  crumbsOf: () => [],
});

// --- 远端栏（绝对路径 / 容器内相对路径两套语义，按标签的协议分发） ---
function fromFileEntry(e: FileEntry): UnifiedEntry {
  return { name: e.name, isDir: e.isDir, size: e.size, modified: e.modified };
}

function remoteList(path: string): Promise<UnifiedEntry[]> {
  const id = backendId();
  if (!id) return Promise.resolve([]);
  const p = isSftp.value ? sftpList(id, path) : fileList(id, path);
  return p.then((list) => list.map(fromFileEntry));
}

/** 容器内相对路径规范化（S3/SMB/NFS）：去首尾分隔符、反斜杠统一为 `/`。 */
function stripRelativePath(p: string): string {
  return p.replace(/^[/\\]+|[/\\]+$/g, "").replace(/\\/g, "/");
}

function remoteJoinPath(p: string, name: string): Promise<string> {
  if (usesRelativePaths.value) {
    // S3 / SMB / NFS：以 `/` 分隔的容器内相对路径，根为空串。
    const base = stripRelativePath(p);
    return Promise.resolve(base ? `${base}/${name}` : name);
  }
  // SFTP / FTP / FTPS：Unix 绝对路径拼接。
  const sep = "/";
  return Promise.resolve(p.endsWith(sep) ? p + name : p + sep + name);
}

function remoteParentOf(p: string): Promise<string | null> {
  if (usesRelativePaths.value) {
    const parts = stripRelativePath(p).split("/").filter(Boolean);
    parts.pop();
    return Promise.resolve(parts.join("/")); // 根（""）的上级仍是根，goUp 自然 no-op。
  }
  // 绝对路径（pwd 解析失败的回退场景）无法可靠计算父目录，返回 null 保持
  // 不动（旧实现会把 "." 的父目录误算成根目录，从家目录"向上"直接跳到 /）。
  if (!p.startsWith("/") && !p.startsWith("\\")) return Promise.resolve(null);
  const parts = p.split("/").filter(Boolean);
  if (parts.length <= 1) return Promise.resolve("/");
  parts.pop();
  return Promise.resolve("/" + parts.join("/"));
}

function remoteCrumbsOf(p: string) {
  if (usesRelativePaths.value) {
    // 根段 label：S3 bucket / SMB 共享名 / NFS 导出路径。
    const label =
      rootLabel.value ||
      (props.tab.protocol === "smb"
        ? "共享根"
        : props.tab.protocol === "nfs"
          ? "导出根"
          : "根");
    const parts = stripRelativePath(p).split("/").filter(Boolean);
    const crumbs = [{ name: label, path: "" }];
    let acc = "";
    for (const part of parts) {
      acc = acc ? `${acc}/${part}` : part;
      crumbs.push({ name: part, path: acc });
    }
    return crumbs;
  }
  // SFTP / FTP / FTPS：兼容 Unix（/）和 Windows（\）分隔符，远程通常用 /。
  if (!p) return [];
  const parts = p.split(/[\\/]/).filter(Boolean);
  const isAbs = p.startsWith("/") || p.startsWith("\\");
  const crumbs = isAbs ? [{ name: "/", path: "/" }] : [];
  let acc = "";
  for (const part of parts) {
    acc = acc ? acc + "/" + part : "/" + part;
    crumbs.push({ name: part, path: acc });
  }
  return crumbs;
}

function remoteNormalizeInput(p: string): string {
  return usesRelativePaths.value ? stripRelativePath(p) : p;
}

const remotePane = useFilePane(remoteList, {
  label: "远端",
  joinPath: remoteJoinPath,
  parentOf: remoteParentOf,
  crumbsOf: remoteCrumbsOf,
  normalizeInput: remoteNormalizeInput,
});

/**
 * 连接就绪（含重连换了句柄）后进入远端根目录；断开则清空远端栏。
 */
watch(
  () => props.tab.connId,
  async (id) => {
    if (!id) {
      remotePane.reset();
      return;
    }
    let root: string;
    if (isSftp.value) {
      // 用 REALPATH 解析会话家目录的绝对路径，之后统一用绝对路径导航；
      // 直接 navigate(".") 会留下相对路径，goUp 会错误地跳到根目录、面包屑
      // 也会把 "." 拼成 "/./..."，与双击进入的目录不一致。
      try {
        root = (await sftpPwd(id)) || "/";
      } catch {
        root = "."; // pwd 失败（老服务器不支持 REALPATH 等）回退相对路径，不阻断。
      }
    } else {
      const account = accounts.accounts.find((a) => a.id === props.tab.target.id);
      // FTP 的根是登录后的 PWD（可能是家目录）；SMB/NFS 是起始子目录；S3 为 bucket 根。
      try {
        root = (await filePwd(id)) || (account ? initialRootFallback(account) : "");
      } catch {
        root = account ? initialRootFallback(account) : "";
      }
    }
    // 等待期间已断开或重连换了句柄：这次导航作废。
    if (props.tab.connId !== id) return;
    await remotePane.navigate(root);
  },
  { immediate: true },
);

const remoteTitle = computed(() => `远端 · ${props.tab.name}`);
const remoteIcon = computed(() => (isSftp.value ? "Connection" : "Files"));
const remotePlaceholder = computed(() => {
  switch (props.tab.protocol) {
    case "sftp":
    case "ftp":
    case "ftps":
      return "远程绝对路径";
    case "smb":
      return "共享根或子路径";
    case "nfs":
      return "导出根或子路径";
    default:
      return "（bucket 根）";
  }
});

// ---------------------------------------------------------------------------
// 目录操作
// ---------------------------------------------------------------------------
async function localMkdir() {
  let name: string;
  try {
    const res = await ElMessageBox.prompt("请输入新目录名称", "新建本地目录", {
      confirmButtonText: "创建",
      cancelButtonText: "取消",
      inputValidator: (v) => !!v?.trim() || "名称不能为空",
    });
    name = res.value.trim();
  } catch {
    return;
  }
  try {
    const full = await join(localPane.path, name);
    await mkdir(full);
    ElMessage.success("已创建目录");
    await localPane.refresh();
  } catch (e) {
    ElMessage.error("创建目录失败: " + String(e));
  }
}

async function joinLocal(name: string): Promise<string> {
  return await join(localPane.path, name);
}

// --- 远端目录操作（SFTP 走 sftp_*，其余协议走 file_*） ---
async function remoteMkdir() {
  const id = backendId();
  if (!id) return;
  let name: string;
  try {
    const res = await ElMessageBox.prompt("请输入新目录名称", "新建远端目录", {
      confirmButtonText: "创建",
      cancelButtonText: "取消",
      inputValidator: (v) => !!v?.trim() || "名称不能为空",
    });
    name = res.value.trim();
  } catch {
    return;
  }
  const full = await remoteJoinPath(remotePane.path, name);
  try {
    if (isSftp.value) await sftpMkdir(id, full);
    else await fileMkdir(id, full);
    ElMessage.success("已创建目录");
    await remotePane.refresh();
  } catch (e) {
    ElMessage.error("创建目录失败: " + String(e));
  }
}

async function remoteRename(entry: UnifiedEntry) {
  const id = backendId();
  if (!id) return;
  let name: string;
  try {
    const res = await ElMessageBox.prompt("请输入新的名称", "重命名", {
      inputValue: entry.name,
      confirmButtonText: "保存",
      cancelButtonText: "取消",
      inputValidator: (v) => !!v?.trim() || "名称不能为空",
    });
    name = res.value.trim();
  } catch {
    return;
  }
  if (name === entry.name) return;
  const oldFull = await remoteJoinPath(remotePane.path, entry.name);
  const newFull = await remoteJoinPath(remotePane.path, name);
  try {
    if (isSftp.value) await sftpRename(id, oldFull, newFull);
    else await fileRename(id, oldFull, newFull);
    ElMessage.success("已重命名");
    await remotePane.refresh();
  } catch (e) {
    ElMessage.error("重命名失败: " + String(e));
  }
}

async function remoteRemove(entry: UnifiedEntry) {
  const id = backendId();
  if (!id) return;
  try {
    await ElMessageBox.confirm(
      entry.isDir
        ? `确定删除远端目录 "${entry.name}" 及其所有内容？`
        : `确定删除远端文件 "${entry.name}"？`,
      "删除",
      { type: "warning", confirmButtonText: "删除", cancelButtonText: "取消" },
    );
  } catch {
    return;
  }
  const full = await remoteJoinPath(remotePane.path, entry.name);
  try {
    if (isSftp.value) await sftpRemove(id, full, entry.isDir);
    else await fileRemove(id, full, entry.isDir);
    ElMessage.success("已删除");
    await remotePane.refresh();
  } catch (e) {
    ElMessage.error("删除失败: " + String(e));
  }
}

// ---------------------------------------------------------------------------
// 上传 / 下载（覆盖保护 + 传输队列）
// ---------------------------------------------------------------------------
async function confirmOverwrite(message: string): Promise<boolean> {
  try {
    await ElMessageBox.confirm(message, "覆盖确认", {
      type: "warning",
      confirmButtonText: "覆盖",
      cancelButtonText: "取消",
    });
    return true;
  } catch {
    return false;
  }
}

/** 远端目标已存在同名文件时弹确认；不存在或 stat 失败放行（stat 失败由传输命令自身报错）。 */
async function confirmRemoteOverwrite(remoteAbs: string, name: string): Promise<boolean> {
  const id = backendId();
  if (!id) return false;
  try {
    if (isSftp.value) await sftpStat(id, remoteAbs);
    else await fileStat(id, remoteAbs);
  } catch {
    return true;
  }
  // 多文件上传是逐个进行的：用户可能已经切到别的标签，提示是全局弹窗，得说清
  // 是哪个连接、哪个目录下的文件。
  return confirmOverwrite(
    `「${props.tab.name}」的 ${remotePane.path || "/"} 下已存在同名文件「${name}」，是否覆盖？`,
  );
}

/** 本地目标已存在同名文件时弹确认。 */
async function confirmLocalOverwrite(localAbs: string, name: string): Promise<boolean> {
  try {
    await fsStat(localAbs);
  } catch {
    return true; // 本地不存在，直接写。
  }
  return confirmOverwrite(`本地已存在同名文件「${name}」，是否覆盖？`);
}

/** 本标签发起的、尚未收到完成事件的任务 id：完成事件全局广播，只刷新自己那侧。 */
const ownTasks = new Set<string>();

async function uploadOne(localAbs: string, name: string) {
  const id = backendId();
  if (!id) {
    ElMessage.warning("请先连接");
    return;
  }
  const remoteAbs = await remoteJoinPath(remotePane.path, name);
  // 覆盖保护：静默覆盖远端同名文件可能丢失远端数据。
  if (!(await confirmRemoteOverwrite(remoteAbs, name))) return;
  const taskId = crypto.randomUUID();
  transfer.add({
    id: taskId,
    name,
    direction: "upload",
    transferred: 0,
    total: 0,
    status: "pending",
    // 仅 SFTP 后端提供取消命令（sftpTransferCancel）。
    cancellable: isSftp.value,
  });
  // 后端命令整体 await（完成才返回），"运行中"须在发起前标记，否则完成后才
  // 更新会覆盖 transfer:done 事件的完成状态。
  transfer.update(taskId, { status: "running" });
  ownTasks.add(taskId);
  fileTabs.transferStarted(props.tab.id);
  try {
    if (isSftp.value) {
      await sftpUpload({ sftpId: id, localPath: localAbs, remotePath: remoteAbs, taskId });
    } else {
      await fileUpload({ backendId: id, localPath: localAbs, remotePath: remoteAbs, taskId });
    }
    ElMessage.success(`上传完成 ${name}`);
  } catch (e) {
    transfer.update(taskId, { status: "error", message: String(e) });
    ElMessage.error("上传失败: " + String(e));
  } finally {
    fileTabs.transferEnded(props.tab.id);
  }
}

/** 下载核心：写入传输队列并按已连接后端发起传输。 */
async function startDownload(remoteAbs: string, savePath: string, name: string, total: number) {
  const id = backendId();
  if (!id) return;
  const taskId = crypto.randomUUID();
  transfer.add({
    id: taskId,
    name,
    direction: "download",
    transferred: 0,
    total,
    status: "pending",
    cancellable: isSftp.value,
    source: props.tab.protocol,
    localPath: savePath,
  });
  transfer.update(taskId, { status: "running" });
  ownTasks.add(taskId);
  fileTabs.transferStarted(props.tab.id);
  try {
    if (isSftp.value) {
      await sftpDownload({ sftpId: id, remotePath: remoteAbs, localPath: savePath, taskId });
    } else {
      await fileDownload({ backendId: id, remotePath: remoteAbs, localPath: savePath, taskId });
    }
    ElMessage.success(`下载完成 ${name}`);
  } catch (e) {
    transfer.update(taskId, { status: "error", message: String(e) });
    ElMessage.error("下载失败: " + String(e));
  } finally {
    fileTabs.transferEnded(props.tab.id);
  }
}

/**
 * 下载远端文件（按钮/方向键入口）：设置了「默认下载目录」时直接落盘（同名
 * 自动加 (n) 后缀，不弹框），否则用 save 对话框选择保存位置（默认落在本地
 * 当前浏览目录）。
 */
async function downloadEntry(entry: UnifiedEntry) {
  if (!backendId()) return;
  if (entry.isDir) {
    ElMessage.warning("暂不支持目录下载");
    return;
  }
  const remoteAbs = await remoteJoinPath(remotePane.path, entry.name);
  let savePath: string;
  const dir = await usableDownloadDir();
  if (dir) {
    savePath = await uniquePathIn(dir, entry.name);
  } else {
    const defaultSave = await joinLocal(entry.name);
    try {
      const picked = await saveFileDialog({ defaultPath: defaultSave });
      if (!picked) return;
      savePath = picked;
    } catch (e) {
      ElMessage.error("选择保存位置失败: " + String(e));
      return;
    }
  }
  await startDownload(remoteAbs, savePath, entry.name, entry.size || 0);
}

/** 拖拽到本地栏的下载：直接落在本地当前目录，弹覆盖确认。 */
async function downloadToCurrentDir(remoteAbs: string, name: string) {
  const localAbs = await joinLocal(name);
  if (!(await confirmLocalOverwrite(localAbs, name))) return;
  await startDownload(remoteAbs, localAbs, name, 0);
}

/** 方向键「→」：上传本地选中条目；未选中（或是目录）时弹文件选择框。 */
async function uploadSelected() {
  if (!backendId()) {
    ElMessage.warning("请先连接");
    return;
  }
  const localFile = localPane.selected;
  if (!localFile || localFile.isDir) {
    try {
      const picked = await openFileDialog({
        multiple: false,
        directory: false,
        defaultPath: localPane.path || undefined,
      });
      if (!picked) return;
      // picked 是绝对路径，提取文件名。
      const name = await basename(picked);
      await uploadOne(picked, name);
      return;
    } catch (e) {
      ElMessage.error("选择文件失败: " + String(e));
      return;
    }
  }
  const full = await joinLocal(localFile.name);
  await uploadOne(full, localFile.name);
}

/** 方向键「←」：下载远端选中文件。 */
function downloadSelected() {
  const remoteFile = remotePane.selected;
  if (!remoteFile || remoteFile.isDir) {
    ElMessage.warning("请选择一个远端文件（暂不支持目录下载）");
    return;
  }
  void downloadEntry(remoteFile);
}

/** 远端栏工具按钮：弹出本地文件选择（可多选）上传。 */
async function pickAndUpload() {
  if (!backendId()) {
    ElMessage.warning("请先连接");
    return;
  }
  try {
    const picked = await openFileDialog({
      defaultPath: localPane.path,
      multiple: true,
      directory: false,
    });
    const paths = Array.isArray(picked) ? picked : picked ? [picked] : [];
    if (paths.length === 0) return;
    for (const p of paths) {
      const name = await basename(p as string);
      await uploadOne(p as string, name);
    }
    await remotePane.refresh();
  } catch (e) {
    ElMessage.error("上传失败: " + String(e));
  }
}

/** 本地行内「上传」按钮。 */
async function onRowUpload(e: UnifiedEntry) {
  if (e.isDir) return;
  const full = await joinLocal(e.name);
  await uploadOne(full, e.name);
}

/** OS 文件拖入页面（父级在激活标签上调用）：上传到远端当前目录。 */
async function uploadPaths(paths: string[]) {
  if (!backendId()) {
    ElMessage.warning("请先连接");
    return;
  }
  for (const p of paths) {
    await uploadOne(p, p.split(/[\\/]/).pop() || p);
  }
  await remotePane.refresh();
}

// 模板 ref 拿到的是 expose 代理，只能访问这里暴露的成员（props 不在其中）：父组件
// 按 tabId 找到激活标签对应的内容组件。
defineExpose({ uploadPaths, tabId: props.tab.id });

/** 覆盖层的「重新连接」：失败信息写回标签，继续显示在覆盖层上。 */
async function reconnect() {
  try {
    await fileTabs.reconnect(props.tab.id);
  } catch {
    /* 错误已写入 tab.error */
  }
}

// ---------------------------------------------------------------------------
// 面板间拖拽传输（HTML5 DnD）
// ---------------------------------------------------------------------------
interface DragPayload {
  source: "local" | "remote";
  entry: UnifiedEntry;
}
const paneDragOver = ref<"local" | "remote" | null>(null);
let dragPayload: DragPayload | null = null;

function onRowDragStart(source: "local" | "remote", entry: UnifiedEntry) {
  if (entry.isDir) return;
  dragPayload = { source, entry };
}

function onPaneDragOver(target: "local" | "remote", e: DragEvent) {
  // preventDefault 才允许后续 drop 触发。
  e.preventDefault();
  if (dragPayload && dragPayload.source !== target) {
    paneDragOver.value = target;
  }
}

function onPaneDragLeave() {
  paneDragOver.value = null;
}

async function onPaneDrop(target: "local" | "remote", e: DragEvent) {
  e.preventDefault();
  paneDragOver.value = null;
  if (!dragPayload || dragPayload.source === target) return;
  if (!backendId()) {
    ElMessage.warning("请先连接");
    return;
  }
  const { entry } = dragPayload;
  dragPayload = null;
  if (target === "remote") {
    // 本地 → 远端 = 上传
    const full = await joinLocal(entry.name);
    void uploadOne(full, entry.name);
  } else {
    // 远端 → 本地 = 下载
    const remoteAbs = await remoteJoinPath(remotePane.path, entry.name);
    void downloadToCurrentDir(remoteAbs, entry.name);
  }
}

// ---------------------------------------------------------------------------
// 生命周期
// ---------------------------------------------------------------------------
let transferDoneUnlisten: UnlistenFn | null = null;
// 组件销毁标志：监听注册未 resolve 前组件可能已卸载，resolve 后据此立即反订阅。
let unmounted = false;

onMounted(async () => {
  // 默认进入本地家目录。
  try {
    await localPane.navigate(await homeDir());
  } catch (e) {
    ElMessage.error("无法读取本地家目录: " + String(e));
  }

  // 传输完成后自动刷新对应侧：upload→刷新远端列表，download→刷新本地列表。
  // 完成事件是全局广播（每个标签的内容组件都在听），只认自己发起的任务。
  // （完成状态本身由 MainLayout 的全局 transfer:done 订阅写入 store。）
  try {
    const fn = await listen<{ taskId: string }>("transfer:done", (e) => {
      if (unmounted || !ownTasks.delete(e.payload.taskId)) return;
      const task = transfer.tasks.find((t) => t.id === e.payload.taskId);
      if (!task) return;
      if (task.direction === "upload") void remotePane.refresh();
      else void localPane.refresh();
    });
    if (unmounted) fn();
    else transferDoneUnlisten = fn;
  } catch (e) {
    console.error("传输完成事件订阅失败:", e);
  }
});

onBeforeUnmount(() => {
  unmounted = true;
  if (transferDoneUnlisten) transferDoneUnlisten();
});
</script>

<template>
  <div class="transfer-pane">
    <template v-if="tab.status === 'connected'">
      <!-- 本地栏 -->
      <FilePane
        :pane="localPane"
        title="本地"
        icon="FolderOpened"
        path-placeholder="本地路径"
        :drag-over="paneDragOver === 'local'"
        row-upload
        draggable-rows
        @upload="onRowUpload"
        @mkdir="localMkdir"
        @drag-start="onRowDragStart('local', $event)"
        @dnd-over="onPaneDragOver('local', $event)"
        @dnd-leave="onPaneDragLeave"
        @dnd-drop="onPaneDrop('local', $event)"
      />

      <!-- 中间传输操作 -->
      <div class="transfer-arrows">
        <el-tooltip content="上传到远端" placement="right">
          <el-button circle type="primary" :icon="'Upload'" @click="uploadSelected" />
        </el-tooltip>
        <el-tooltip content="从远端下载" placement="right">
          <el-button circle :icon="'Download'" @click="downloadSelected" />
        </el-tooltip>
      </div>

      <!-- 远端栏 -->
      <FilePane
        :pane="remotePane"
        :title="remoteTitle"
        :icon="remoteIcon"
        :path-placeholder="remotePlaceholder"
        :drag-over="dragOver || paneDragOver === 'remote'"
        row-download
        row-rename
        row-remove
        draggable-rows
        @download="downloadEntry"
        @rename="remoteRename"
        @remove="remoteRemove"
        @mkdir="remoteMkdir"
        @drag-start="onRowDragStart('remote', $event)"
        @dnd-over="onPaneDragOver('remote', $event)"
        @dnd-leave="onPaneDragLeave"
        @dnd-drop="onPaneDrop('remote', $event)"
      >
        <template #tools>
          <el-tooltip content="选择文件上传" placement="bottom">
            <el-button circle size="small" type="primary" :icon="'Plus'" @click="pickAndUpload" />
          </el-tooltip>
          <el-tooltip content="断开连接（标签页保留，可重新连接）" placement="bottom">
            <el-button circle size="small" :icon="'SwitchButton'" @click="emit('disconnect')" />
          </el-tooltip>
        </template>
      </FilePane>
    </template>

    <!-- 连接中 -->
    <div v-else-if="tab.status === 'connecting'" class="pane-status">连接中…</div>

    <!-- 连接失败 / 已断开 -->
    <div v-else class="pane-overlay">
      <div class="overlay-card">
        <div class="overlay-title">
          {{ tab.status === "error" ? "连接失败" : "连接已断开" }}
        </div>
        <div v-if="tab.error" class="overlay-error">{{ tab.error }}</div>
        <div class="overlay-actions">
          <el-button type="primary" :icon="'Refresh'" @click="reconnect">重新连接</el-button>
          <el-button @click="emit('close')">关闭标签页</el-button>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped lang="scss">
.transfer-pane {
  display: flex;
  align-items: stretch;
  width: 100%;
  height: 100%;
  gap: 8px;
  padding: 8px;
  box-sizing: border-box;
  min-height: 0;
  overflow: hidden;
}

/* 中间传输按钮 */
.transfer-arrows {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 10px;
  padding: 0 2px;
  flex-shrink: 0;
}

.pane-status {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 100%;
  color: var(--el-text-color-secondary);
}

/* 连接失败 / 已断开 */
.pane-overlay {
  flex: 1;
  display: flex;
  align-items: center;
  justify-content: center;
  min-width: 0;
}
.overlay-card {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 12px;
  max-width: 80%;
  padding: 24px 32px;
  background: var(--el-bg-color-overlay);
  border: 1px solid var(--el-border-color-lighter);
  border-radius: var(--app-radius-xl);
  box-shadow: var(--app-shadow-2);
}
.overlay-title {
  font-size: 14px;
  color: var(--el-text-color-secondary);
}
.overlay-error {
  max-width: 480px;
  font-size: 12px;
  line-height: 1.6;
  color: var(--el-color-danger);
  word-break: break-all;
  text-align: center;
}
.overlay-actions {
  display: flex;
  gap: 8px;
}
</style>
