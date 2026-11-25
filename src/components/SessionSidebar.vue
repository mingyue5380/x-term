<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { useRouter } from "vue-router";
import { ElMessage, ElMessageBox } from "element-plus";
import type { TreeInstance } from "element-plus";
import { useSessionsStore, type TreeNode } from "@/stores/sessions";
import { useTerminalsStore } from "@/stores/terminals";
import { useDesktopsStore } from "@/stores/desktops";
import { useDesktopTabsStore } from "@/stores/desktopTabs";
import { useSettingsStore } from "@/stores/settings";
import { AuthType, type Group, type Session } from "@/api/types";
import { credentialSave } from "@/api/vault";
import { remoteDesktopLaunch, type Desktop } from "@/api/remote_desktop";
import { parseQuickConnect, type QuickConnectTarget } from "@/utils/quickConnect";
import { useMenuKeyboard } from "@/composables/useMenuKeyboard";
import SessionDialog from "./SessionDialog.vue";
import EmptyState from "./EmptyState.vue";

const sessionsStore = useSessionsStore();
const terminalsStore = useTerminalsStore();
const desktopsStore = useDesktopsStore();
const desktopTabs = useDesktopTabsStore();
const settings = useSettingsStore();
const router = useRouter();

/** 收起侧栏（由 MainLayout 处理：隐藏侧栏并显示窄条展开按钮）。 */
const emit = defineEmits<{ (e: "collapse"): void }>();

// --- 过滤 ---------------------------------------------------------------
const filter = ref("");
const filterText = computed(() => filter.value.trim().toLowerCase());

const treeRef = ref<TreeInstance | null>(null);
const filterInputRef = ref<{ focus: () => void } | null>(null);
const treeProps = { label: "label", children: "children" };

// el-tree 通过 ref.filter 调用触发 filter-node-method。
watch(filterText, (v) => treeRef.value?.filter(v));

/** 聚焦搜索框（供全局快捷键 focusSessions 调用）。 */
function focusFilter() {
  filterInputRef.value?.focus();
}

defineExpose({ focusFilter });

function filterNode(value: string, data: TreeNode) {
  if (!value) return true;
  if (data.type === "session") return data.label.toLowerCase().includes(value);
  // 分组：本身匹配或包含匹配的子节点（el-tree 默认会保留父节点）。
  return data.label.toLowerCase().includes(value);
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

const isEmpty = computed(
  () => sessionsStore.terminalSessions.length === 0 && sessionsStore.groups.length === 0
);

// --- 快速连接 ---------------------------------------------------------------
// 搜索框输入连接串（ssh://user@host:port / ssh host / user@host:port）时，
// 在搜索结果上方显示"连接"条目：解析 → 存会话 → 连接，免去新建表单。
const quickTarget = computed<QuickConnectTarget | null>(() => {
  const t = filter.value.trim();
  if (!t) return null;
  return parseQuickConnect(t);
});

async function quickConnect() {
  const target = quickTarget.value;
  if (!target) return;
  let credentialId: string | null = null;
  // URI 中携带的密码入保险库（明文不落 settings/DB）。
  if (target.password) {
    try {
      credentialId = await credentialSave({
        name: `quick-${target.label}`,
        kind: "password",
        value: target.password,
      });
    } catch (e) {
      ElMessage.error("保存密码失败（保险库可能未解锁）: " + String(e));
      return;
    }
  }
  const now = new Date().toISOString();
  // rdp/vnc 走远程桌面链路（独立的 Desktop 数据源 + 桥接），不能进终端
  // connect_session——后端会把 3389/5900 端口当 SSH 握手，必然失败，
  // 且 protocol=rdp 的 Session 会被终端侧栏过滤成不可见的幽灵会话。
  if (target.protocol === "rdp" || target.protocol === "vnc") {
    const desktop: Desktop = {
      id: `d-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`,
      name: target.label,
      protocol: target.protocol,
      host: target.host,
      port: target.port,
      username: target.username || null,
      credentialId,
      groupId: null,
      desktopSize: null,
      sortOrder: 0,
      createdAt: now,
      updatedAt: now,
    };
    try {
      await desktopsStore.save(desktop);
    } catch (e) {
      ElMessage.error("保存桌面连接失败: " + String(e));
      return;
    }
    filter.value = "";
    // 切到远程桌面页（KeepAlive，已加载不重挂载），再按设置的客户端模式连接
    //（与 RemoteDesktopView.connect 同一规则）。
    router.push({ name: "remote" });
    if (!settings.loaded) await settings.load().catch(() => {});
    const mode =
      target.protocol === "vnc"
        ? settings.terminal.desktopClients.vnc
        : settings.terminal.desktopClients.rdp;
    try {
      if (mode === "app") {
        // 内嵌 RDP 走 NLA 认证，必须带用户名和密码。
        if (target.protocol === "rdp" && (!target.username || !target.password)) {
          ElMessage.warning("内嵌 RDP 需要用户名和密码：请在远程桌面页编辑补充，或切换为系统客户端");
          return;
        }
        await desktopTabs.open(desktop, target.password);
      } else {
        const msg = await remoteDesktopLaunch({
          protocol: target.protocol,
          host: target.host,
          port: target.port,
          username: target.username || undefined,
          password: target.password,
        });
        ElMessage.success(msg);
      }
    } catch (e) {
      ElMessage.error("连接失败: " + String(e));
    }
    return;
  }
  const session: Session = {
    id: crypto.randomUUID(),
    name: target.label,
    groupId: null,
    host: target.host,
    port: target.port,
    username: target.username || "",
    authType: AuthType.Password,
    credentialId,
    keyPath: null,
    jumpSessionId: null,
    startupScript: null,
    tags: null,
    color: null,
    sortOrder: 0,
    createdAt: now,
    updatedAt: now,
    protocol: target.protocol,
  };
  try {
    await sessionsStore.saveSession(session);
  } catch (e) {
    ElMessage.error("保存会话失败: " + String(e));
    return;
  }
  filter.value = "";
  await connectSession(session);
}

// --- 对话框 -------------------------------------------------------------
const dialogVisible = ref(false);
const editingSession = ref<Session | null>(null);
const defaultGroupId = ref<string | null>(null);

// --- 服务器监控（以页签打开，与终端同栏；仅 SSH 会话） ----------------------

/** 是否 SSH 会话（监控仅对 SSH 有意义；旧数据无 protocol 视为 ssh）。 */
function isSshSession(s: Session): boolean {
  return s.protocol === "ssh" || !s.protocol;
}

/** 打开服务器监控页签（终端页旁的独立页签，由 terminals store 承载）。 */
function openMonitor(s: Session) {
  if (!isSshSession(s)) return;
  terminalsStore.openMonitor(s);
}

/** 打开文件树页签（与监控同类的独立页签：浏览远程目录并只读查看文件）。 */
function openFiles(s: Session) {
  if (!isSshSession(s)) return;
  terminalsStore.openFiles(s);
}

function openNewSession(groupId: string | null = null) {
  editingSession.value = null;
  defaultGroupId.value = groupId;
  dialogVisible.value = true;
}

function openEditSession(s: Session) {
  editingSession.value = s;
  defaultGroupId.value = s.groupId;
  dialogVisible.value = true;
}

async function duplicateSession(s: Session) {
  const now = new Date().toISOString();
  const copy: Session = {
    ...s,
    id: crypto.randomUUID(),
    name: `${s.name} 副本`,
    credentialId: s.credentialId, // 共享同一凭据 id
    createdAt: now,
    updatedAt: now,
  };
  try {
    await sessionsStore.saveSession(copy);
    ElMessage.success("已复制会话");
  } catch (e) {
    ElMessage.error("复制失败: " + String(e));
  }
}

// --- 连接 ---------------------------------------------------------------
async function connectSession(s: Session) {
  const msg = ElMessage.info({ message: `正在连接 ${s.name}...`, duration: 0 });
  try {
    // 认证失败时 open 返回 false（已保留 tab 并弹手动认证框），不提示"已连接"。
    const ok = await terminalsStore.open(s);
    msg.close();
    if (ok) ElMessage.success(`已连接 ${s.name}`);
  } catch (e) {
    msg.close();
    // "连接已取消"不是失败：连接等待期间用户关闭了 tab（含快速双击会话时
    // 旧占位被新打开替换的场景）——弹"连接失败"是刺眼误报，静默即可。
    if (String(e).includes("连接已取消")) return;
    ElMessage.error("连接失败: " + String(e));
  }
}

// --- 点击 / 交互 --------------------------------------------------------
// 单击会话节点即连接（更顺手，符合常见终端管理器习惯）。
// 分组节点单击切换展开/折叠（此前依赖 expand-on-click-node=false 只点箭头，
// 现在点击标签也能展开，避免误连会话）。
function onNodeClick(data: TreeNode) {
  if (data.type === "session") connectSession(data.raw as Session);
  else {
    // 分组节点：切换展开/折叠。toggleExpand 未在 TreeInstance 类型中导出，
    // 用文档化的 getNode + expand/collapse 等价实现。
    const node = treeRef.value?.getNode(data.id);
    if (node) {
      if (node.expanded) node.collapse();
      else node.expand();
    }
  }
}

// --- 右键菜单（fixed 浮层，右键 / 悬停「更多」共用） ----------------------
// 树节点与「最近」列表共用同一份菜单定义：右键在光标处打开，「更多」按钮在
// 按钮下方打开；窗口右/下边缘按菜单估算尺寸钳制坐标，避免超出视口。
type MenuCommand =
  | "connect"
  | "monitor"
  | "files"
  | "edit"
  | "copy"
  | "delete"
  | "newChild"
  | "rename";

interface MenuItem {
  key: MenuCommand;
  label: string;
  icon: string;
  /** 与前一项之间画分隔线。 */
  divided?: boolean;
}

/** 菜单宽度估算（钳制坐标用）。 */
const MENU_W = 168;

/** 菜单浮层状态（node 为 null 时关闭）。 */
const menu = ref<{ x: number; y: number; node: TreeNode | null }>({
  x: 0,
  y: 0,
  node: null,
});
/** 菜单根元素（键盘导航用）。 */
const menuEl = ref<HTMLElement | null>(null);

/** 按节点类型生成菜单项（会话：仅 SSH 会话提供监控/文件树）。 */
function menuItemsFor(node: TreeNode): MenuItem[] {
  if (node.type === "session") {
    const items: MenuItem[] = [{ key: "connect", label: "连接", icon: "Link" }];
    if (isSshSession(node.raw as Session)) {
      items.push(
        { key: "monitor", label: "服务器监控", icon: "DataLine" },
        { key: "files", label: "文件树", icon: "FolderOpened" }
      );
    }
    items.push(
      { key: "edit", label: "编辑", icon: "Edit" },
      { key: "copy", label: "复制", icon: "CopyDocument" },
      { key: "delete", label: "删除", icon: "Delete", divided: true }
    );
    return items;
  }
  return [
    { key: "newChild", label: "新建子会话", icon: "Plus" },
    { key: "rename", label: "重命名", icon: "EditPen" },
    { key: "delete", label: "删除", icon: "Delete", divided: true },
  ];
}

/** 当前菜单项。 */
const menuItems = computed<MenuItem[]>(() =>
  menu.value.node ? menuItemsFor(menu.value.node) : []
);

/** 菜单高度估算：项 30px + 分隔线 9px + 容器上下内边距 8px。 */
function estimateMenuHeight(node: TreeNode): number {
  const items = menuItemsFor(node);
  return items.length * 30 + (items.some((i) => i.divided) ? 9 : 0) + 8;
}

function openMenu(node: TreeNode, x: number, y: number) {
  menu.value = {
    x: Math.max(8, Math.min(x, window.innerWidth - MENU_W - 8)),
    y: Math.max(8, Math.min(y, window.innerHeight - estimateMenuHeight(node) - 8)),
    node,
  };
  void focusFirst();
}

function closeMenu() {
  menu.value.node = null;
}

const {
  focusFirst,
  onKeydown: onMenuKeydown,
  onItemKeydown: onMenuItemKeydown,
} = useMenuKeyboard(menuEl, closeMenu);

/** 最近列表会话节点的菜单数据（与树节点同构）。 */
function recentNode(s: Session): TreeNode {
  return { type: "session", id: s.id, label: s.name, raw: s };
}

function onRecentContextMenu(s: Session, e: MouseEvent) {
  openMenu(recentNode(s), e.clientX, e.clientY);
}

function onNodeContextMenu(data: TreeNode, e: MouseEvent) {
  openMenu(data, e.clientX, e.clientY);
}

/** 悬停「更多」按钮：在按钮下方打开同一菜单。 */
function onMoreClick(node: TreeNode, e: MouseEvent) {
  const rect = (e.currentTarget as HTMLElement).getBoundingClientRect();
  openMenu(node, rect.left, rect.bottom + 4);
}

function onMenuCommand(cmd: MenuCommand) {
  const node = menu.value.node;
  closeMenu();
  if (!node) return;
  if (node.type === "session") {
    const s = node.raw as Session;
    switch (cmd) {
      case "connect":
        connectSession(s);
        break;
      case "monitor":
        openMonitor(s);
        break;
      case "files":
        openFiles(s);
        break;
      case "edit":
        openEditSession(s);
        break;
      case "copy":
        duplicateSession(s);
        break;
      case "delete":
        confirmDeleteSession(s);
        break;
    }
  } else {
    const g = node.raw as Group;
    switch (cmd) {
      case "newChild":
        openNewSession(g.id);
        break;
      case "rename":
        renameGroup(g);
        break;
      case "delete":
        confirmDeleteGroup(g);
        break;
    }
  }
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
onUnmounted(() => {
  window.removeEventListener("click", onWindowClick);
  window.removeEventListener("keydown", onWindowKeydown);
});

async function confirmDeleteSession(s: Session) {
  try {
    await ElMessageBox.confirm(
      `确定删除会话 "${s.name}" 吗？`,
      "删除会话",
      { type: "warning", confirmButtonText: "删除", cancelButtonText: "取消" }
    );
  } catch {
    return;
  }
  try {
    await sessionsStore.removeSession(s.id);
    // 关闭该会话已开的终端 tab：否则 tab 悬空（重连/重试都会因配置
    // 不存在而失败，用户对着无法恢复的终端）。
    await terminalsStore.closeBySessionId(s.id);
    ElMessage.success("已删除");
  } catch (e) {
    ElMessage.error("删除失败: " + String(e));
  }
}

async function confirmDeleteGroup(g: Group) {
  const hasChild = sessionsStore.terminalSessions.some((s) => s.groupId === g.id);
  try {
    await ElMessageBox.confirm(
      hasChild
        ? `分组 "${g.name}" 下仍有会话，删除分组后会话将变为无分组。继续？`
        : `确定删除分组 "${g.name}" 吗？`,
      "删除分组",
      { type: "warning", confirmButtonText: "删除", cancelButtonText: "取消" }
    );
  } catch {
    return;
  }
  try {
    await sessionsStore.removeGroup(g.id);
    ElMessage.success("已删除");
  } catch (e) {
    ElMessage.error("删除失败: " + String(e));
  }
}

async function createRootGroup() {
  let name: string;
  try {
    const res = await ElMessageBox.prompt("请输入分组名称", "新建分组", {
      confirmButtonText: "创建",
      cancelButtonText: "取消",
      inputValidator: (v) => !!v?.trim() || "名称不能为空",
    });
    name = res.value;
  } catch {
    return;
  }
  const now = new Date().toISOString();
  try {
    await sessionsStore.saveGroup({
      id: crypto.randomUUID(),
      name: name.trim(),
      parentId: null,
      sortOrder: 0,
      createdAt: now,
    });
    ElMessage.success("已创建分组");
  } catch (e) {
    ElMessage.error("创建分组失败: " + String(e));
  }
}

async function renameGroup(g: Group) {
  let name: string;
  try {
    const res = await ElMessageBox.prompt("请输入新的分组名称", "重命名分组", {
      inputValue: g.name,
      confirmButtonText: "保存",
      cancelButtonText: "取消",
      inputValidator: (v) => !!v?.trim() || "名称不能为空",
    });
    name = res.value;
  } catch {
    return;
  }
  try {
    await sessionsStore.saveGroup({ ...g, name: name.trim() });
    ElMessage.success("已重命名");
  } catch (e) {
    ElMessage.error("重命名失败: " + String(e));
  }
}

// 默认展开所有分组。
const defaultExpandedKeys = computed(() => sessionsStore.groups.map((g) => g.id));

// --- 拖拽分组 ---------------------------------------------------------------
// 只允许会话节点被拖拽，分组不可拖。
function allowDrag(node: { data: TreeNode }) {
  return node.data.type === "session";
}

// 放置规则：inner 只能放到分组上；prev/next 允许（用于调整归属）。
function allowDrop(
  _draggingNode: { data: TreeNode },
  dropNode: { data: TreeNode },
  type: "prev" | "inner" | "next"
) {
  if (type === "inner") {
    return dropNode.data.type === "group";
  }
  // prev / next：不允许放在分组正旁边（避免歧义），只允许放在会话节点旁。
  return dropNode.data.type === "session";
}

// 拖拽完成后持久化 groupId 变更。
async function onNodeDrop(
  draggingNode: { data: TreeNode },
  dropNode: { data: TreeNode },
  dropType: "prev" | "inner" | "next"
) {
  const session = draggingNode.data.raw as Session;
  let newGroupId: string | null = null;

  if (dropType === "inner") {
    // 放入分组内部。
    newGroupId = dropNode.data.id;
  } else {
    // prev / next：取目标会话的 groupId（可能为 null = 根级）。
    const targetSession = dropNode.data.raw as Session;
    newGroupId = targetSession.groupId ?? null;
  }

  if (newGroupId === session.groupId) return; // 无变化

  try {
    await sessionsStore.saveSession({ ...session, groupId: newGroupId });
    const groupName = newGroupId
      ? sessionsStore.groups.find((g) => g.id === newGroupId)?.name
      : null;
    ElMessage.success(
      groupName ? `已移动到分组 "${groupName}"` : "已移至未分组"
    );
  } catch (e) {
    ElMessage.error("移动失败: " + String(e));
    // 恢复树状态。
    await sessionsStore.load();
  }
}
</script>

<template>
  <aside class="session-sidebar">
    <!-- 顶部标题 + 操作 -->
    <header class="sidebar-header">
      <span class="title">会话</span>
      <div class="actions">
        <el-tooltip content="收起侧栏" placement="bottom">
          <el-button circle size="small" :icon="'DArrowLeft'" @click="emit('collapse')" />
        </el-tooltip>
        <el-tooltip content="新建会话" placement="bottom">
          <el-button
            circle
            size="small"
            :icon="'Plus'"
            @click="openNewSession(null)"
          />
        </el-tooltip>
        <el-tooltip content="新建分组" placement="bottom">
          <el-button
            circle
            size="small"
            :icon="'FolderAdd'"
            @click="createRootGroup"
          />
        </el-tooltip>
      </div>
    </header>

    <!-- 搜索 -->
    <div class="search-wrap">
      <el-input
        ref="filterInputRef"
        v-model="filter"
        placeholder="搜索会话"
        clearable
        :prefix-icon="'Search'"
        size="small"
      />
    </div>

    <!-- 快速连接：输入连接串（如 ssh://root@10.0.0.1）时出现 -->
    <div v-if="quickTarget" class="quick-connect">
      <div
        class="quick-connect-item"
        role="button"
        tabindex="0"
        @click="quickConnect"
        @keydown.enter.prevent="quickConnect"
      >
        <el-icon class="quick-connect-icon"><Promotion /></el-icon>
        <span class="quick-connect-label">
          连接
          <span class="quick-connect-target">{{ quickTarget.label }}</span>
        </span>
        <span class="quick-connect-proto">{{ quickTarget.protocol.toUpperCase() }}</span>
      </div>
    </div>

    <!-- 最近连接（最近成功连接的会话，单击连接；Ctrl+T 会连第一个） -->
    <div v-if="sessionsStore.recentSessions.length" class="recent-section">
      <div class="recent-header">
        <el-icon class="recent-icon"><Clock /></el-icon>
        <span>最近</span>
      </div>
      <div
        v-for="s in sessionsStore.recentSessions"
        :key="s.id"
        class="recent-item"
        @contextmenu.prevent="onRecentContextMenu(s, $event)"
      >
        <span
          class="recent-name"
          :style="s.color ? { borderLeftColor: s.color } : undefined"
          :title="`${s.username}@${s.host}:${s.port}`"
          role="button"
          tabindex="0"
          @click="connectSession(s)"
          @keydown.enter.prevent="connectSession(s)"
          >{{ s.name }}</span
        >
        <!-- 悬浮「更多」：打开与右键相同的菜单（stop 防止触发节点点击） -->
        <span class="recent-menu" @click.stop="onMoreClick(recentNode(s), $event)">
          <el-icon class="node-menu-icon"><MoreFilled /></el-icon>
        </span>
      </div>
    </div>

    <!-- 树 -->
    <div class="tree-wrap">
      <el-tree
        v-if="!isEmpty"
        ref="treeRef"
        :data="sessionsStore.terminalTree"
        :props="treeProps"
        node-key="id"
        :default-expanded-keys="defaultExpandedKeys"
        :filter-node-method="filterNode"
        :expand-on-click-node="false"
        :highlight-current="true"
        draggable
        :allow-drag="allowDrag"
        :allow-drop="allowDrop"
        @node-click="onNodeClick"
        @node-drop="onNodeDrop"
      >
        <template #default="{ data }">
          <div
            class="tree-node"
            :class="{ 'is-group': data.type === 'group' }"
            @contextmenu.prevent="onNodeContextMenu(data, $event)"
          >
            <span class="node-label">
              <el-icon v-if="data.type === 'group'" class="node-icon">
                <Folder />
              </el-icon>
              <el-icon v-else class="node-icon">
                <Monitor />
              </el-icon>
              <span
                class="node-text"
                :style="
                  data.type === 'session' && (data.raw as Session).color
                    ? { borderLeftColor: String((data.raw as Session).color) }
                    : undefined
                "
              >
                <!-- 搜索时高亮匹配子串 -->
                <template v-for="(p, i) in highlightParts(data.label)" :key="i">
                  <mark v-if="p.hit" class="hl">{{ p.text }}</mark>
                  <template v-else>{{ p.text }}</template>
                </template>
              </span>
            </span>

            <!-- 悬浮「更多」：打开与右键相同的菜单（stop 防止触发节点点击/拖拽） -->
            <span class="node-menu" @click.stop="onMoreClick(data, $event)">
              <el-icon class="node-menu-icon"><MoreFilled /></el-icon>
            </span>
          </div>
        </template>
      </el-tree>

      <!-- 空状态 -->
      <EmptyState
        v-else
        class="empty-state"
        icon="Connection"
        title="还没有会话，点击右上角新建"
        size="sm"
      >
        <el-button type="primary" size="small" @click="openNewSession(null)">
          新建会话
        </el-button>
      </EmptyState>
    </div>

    <!-- 会话/分组菜单（fixed 浮层，右键或「更多」按钮打开，视口钳制） -->
    <div
      v-if="menu.node"
      ref="menuEl"
      class="session-menu"
      role="menu"
      tabindex="-1"
      :style="{ left: menu.x + 'px', top: menu.y + 'px' }"
      @keydown="onMenuKeydown"
      @click.stop
    >
      <template v-for="(item, i) in menuItems" :key="item.key">
        <div v-if="item.divided && i > 0" class="session-menu-sep" />
        <div
          class="session-menu-item"
          role="menuitem"
          tabindex="-1"
          @keydown="onMenuItemKeydown"
          @click="onMenuCommand(item.key)"
        >
          <el-icon class="session-menu-icon">
            <component :is="item.icon" />
          </el-icon>
          <span>{{ item.label }}</span>
        </div>
      </template>
    </div>

    <!-- 新建/编辑对话框 -->
    <SessionDialog
      v-model:visible="dialogVisible"
      :session="editingSession"
      :default-group-id="defaultGroupId"
    />
  </aside>
</template>

<style scoped lang="scss">
.session-sidebar {
  display: flex;
  flex-direction: column;
  /* 宽度由父级 inline style 控制（MainLayout 拖拽调整） */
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

/* 分区标题：小字号 + 字距，贴近专业工具侧栏惯例 */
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

/* --- 最近连接 --- */
.recent-section {
  padding: 2px 4px 8px;
  margin-bottom: 4px;
  border-bottom: 1px solid var(--el-border-color-lighter);
}
.recent-header {
  display: flex;
  align-items: center;
  gap: 4px;
  padding: 2px 4px 6px;
  font-size: 11px;
  color: var(--el-text-color-placeholder);
  letter-spacing: 1px;
}
.recent-icon {
  font-size: 12px;
}
.recent-item {
  display: flex;
  align-items: center;
  height: 28px;
  padding: 0 2px;
  border-radius: var(--app-radius-sm);
  transition: background-color 0.15s ease;
}
.recent-item:hover {
  background: var(--el-fill-color-light);
}
.recent-name {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  cursor: pointer;
  font-size: 13px;
  color: var(--el-text-color-primary);
  padding: 2px 6px;
  border-left: 3px solid transparent;
  transition: color 0.15s ease;
}
.recent-item:hover .recent-name {
  color: var(--el-color-primary);
}
.recent-menu {
  /* 常驻占位，避免悬停出现"更多"时挤压名称文本 */
  display: flex;
  visibility: hidden;
  align-items: center;
  cursor: pointer;
  padding: 2px;
}
.recent-item:hover .recent-menu,
.recent-menu:focus-within {
  visibility: visible;
}

/* 快速连接条目 */
.quick-connect {
  padding: 0 4px 8px;
  margin-bottom: 4px;
  border-bottom: 1px solid var(--el-border-color-lighter);
}
.quick-connect-item {
  display: flex;
  align-items: center;
  gap: 6px;
  height: 30px;
  padding: 0 6px;
  border-radius: var(--app-radius-sm);
  cursor: pointer;
  transition: background-color 0.15s ease;
}
.quick-connect-item:hover {
  background: var(--el-fill-color-light);
}
.quick-connect-icon {
  font-size: 13px;
  color: var(--el-color-primary);
}
.quick-connect-label {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-size: 13px;
  color: var(--el-text-color-secondary);
}
.quick-connect-target {
  color: var(--el-color-primary);
  font-weight: 600;
}
.quick-connect-proto {
  flex-shrink: 0;
  font-size: 10px;
  line-height: 1;
  padding: 3px 5px;
  border-radius: var(--app-radius-xs);
  color: var(--el-color-primary);
  background: var(--el-color-primary-light-9);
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
  padding: 0 4px;
}

/* el-tree 节点高度统一 28px，圆角行 + 平滑过渡 */
.tree-wrap :deep(.el-tree-node__content) {
  height: 28px;
  border-radius: var(--app-radius-sm);
  transition: background-color 0.15s ease;
}

.tree-wrap :deep(.el-tree-node__content:hover) {
  background: var(--el-fill-color-light);
}

.tree-wrap :deep(.el-tree-node.is-current > .el-tree-node__content) {
  background: var(--el-color-primary-light-9);
}
.tree-wrap :deep(.el-tree-node.is-current > .el-tree-node__content .node-label) {
  color: var(--el-color-primary);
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
  padding-left: 6px;
  border-left: 3px solid transparent;
}

.node-menu {
  /* 常驻占位，避免悬停出现"更多"时树节点文字被挤动 */
  display: flex;
  visibility: hidden;
  align-items: center;
  cursor: pointer;
  padding: 2px;
}

.tree-node:hover .node-menu,
.node-menu:focus-within {
  visibility: visible;
}

.node-menu-icon {
  font-size: 14px;
  color: var(--el-text-color-secondary);
  border-radius: var(--app-radius-sm);
}

.node-menu-icon:hover {
  color: var(--el-color-primary);
  background: var(--el-fill-color);
}

/* --- 会话右键菜单（fixed 浮层，视觉对齐 TabBar 的 .tab-menu） --- */
.session-menu {
  position: fixed;
  min-width: 168px;
  background: var(--el-bg-color-overlay);
  border: 1px solid var(--el-border-color-lighter);
  border-radius: var(--app-radius-md);
  box-shadow: var(--app-shadow-2);
  padding: 4px;
  /* 与 TabBar / SqlConsoleView 菜单同层级（高于 el-dialog 遮罩）。 */
  z-index: 3000;
}

.session-menu-item {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 6px 10px;
  border-radius: var(--app-radius-xs);
  font-size: 13px;
  line-height: 18px;
  color: var(--el-text-color-primary);
  cursor: pointer;
  transition: background-color 0.12s ease, color 0.12s ease;
}

.session-menu-item:hover,
.session-menu-item:focus-visible {
  background: var(--el-color-primary-light-9);
  color: var(--el-color-primary);
  outline: none;
}

.session-menu-icon {
  font-size: 14px;
  color: var(--el-text-color-secondary);
}

.session-menu-item:hover .session-menu-icon {
  color: inherit;
}

.session-menu-sep {
  height: 1px;
  background: var(--el-border-color-lighter);
  margin: 4px 6px;
}

/* 空状态 */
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
