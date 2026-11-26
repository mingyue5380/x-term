import { defineStore } from "pinia";
import { reactive, ref } from "vue";
import { sftpClose } from "@/api/sftp";
import { fileConnect, fileDisconnect, type FileBackendKind } from "@/api/fileBackend";
import { openSftpForSession } from "@/api/session";
import { useFileAccountsStore } from "@/stores/fileAccounts";
import { useSessionsStore } from "@/stores/sessions";

/**
 * 文件页的传输标签页：每个标签是一条到目标的连接，内容区是本地 / 远端双栏。
 *
 * 与终端页 terminals、桌面页 desktopTabs 相互独立。点击目标树里的节点 → open
 * （同一目标只开一个标签；已开的直接激活，断开 / 失败的顺带重连）→ 占位标签
 * → 建立连接（SFTP 走 open_sftp_for_session，其余走 file_connect）→ 填充
 * connId，内容区（FileTransferPane）据此列目录。关闭标签即断开连接；断开后
 * 标签保留、可重连。
 */

/** 连接目标类型："sftp" = SSH 会话；"account" = 文件存储账号。 */
export type FileTargetKind = "sftp" | "account";

export type FileTabStatus = "connecting" | "connected" | "disconnected" | "error";

export interface FileTab {
  id: string;
  /** 去重键（`<kind>:<id>`）：同一目标只开一个标签页。 */
  targetKey: string;
  target: { kind: FileTargetKind; id: string };
  /** 标签标题（会话名 / 账号名）。 */
  name: string;
  /** 已连接（或正在连接）的后端协议。 */
  protocol: "sftp" | FileBackendKind;
  status: FileTabStatus;
  /** 最近一次连接失败的错误信息。 */
  error: string | null;
  /** 连接句柄：SFTP 的 sftpId、其余后端的 backendId；未连接为空串。 */
  connId: string;
  /** 进行中的传输数：关闭 / 断开前据此提示。 */
  activeTransfers: number;
}

/** 目标键：树节点、标签去重与按目标关标签共用。 */
export function fileTargetKey(kind: FileTargetKind, id: string): string {
  return `${kind}:${id}`;
}

/**
 * 「连接途中标签被关闭」之后，文件账号的后端连接延迟多久再关（见 establish）：
 * 留出用户重新点开同一账号、拿到同一个句柄的时间。
 */
const CANCELLED_CONNECT_CLOSE_DELAY_MS = 3000;

export const useFileTabsStore = defineStore("fileTabs", () => {
  const tabs = ref<FileTab[]>([]);
  const activeId = ref<string | null>(null);
  /** 目标树是否收起。放在 store 里：页面被 KeepAlive 丢弃后重进仍保持。 */
  const sidebarCollapsed = ref(false);

  const sessionsStore = useSessionsStore();
  const accountsStore = useFileAccountsStore();

  function find(key: string): FileTab | undefined {
    return tabs.value.find((t) => t.id === key);
  }

  /** 目标的展示名与协议（会话 / 账号此刻可能已被删除，取不到时回退到 id）。 */
  function describe(kind: FileTargetKind, id: string) {
    if (kind === "sftp") {
      const s = sessionsStore.sessions.find((x) => x.id === id);
      return { name: s?.name ?? id, protocol: "sftp" as const };
    }
    const a = accountsStore.accounts.find((x) => x.id === id);
    return { name: a?.name ?? id, protocol: a?.kind ?? "s3" };
  }

  /**
   * 为标签建立连接（是否该连由调用方判断）。重连时先关掉旧连接。失败把错误
   * 写进标签并 re-throw；连接期间标签已被关闭的话，后端连接已经建立，关掉它
   * 后静默返回（标签都没了，不需要再报错）。
   */
  async function establish(tab: FileTab) {
    await release(tab);
    tab.protocol = describe(tab.target.kind, tab.target.id).protocol;
    tab.status = "connecting";
    tab.error = null;
    const isSftpTarget = tab.target.kind === "sftp";
    let connId: string;
    try {
      connId = isSftpTarget
        ? await openSftpForSession(tab.target.id)
        : await fileConnect(tab.target.id);
    } catch (e) {
      tab.status = "error";
      tab.error = String(e);
      throw e;
    }
    if (!tabs.value.includes(tab)) {
      // 连接期间标签被关闭：后端连接已经建立，收掉它。SFTP 每次打开都是新句柄，
      // 直接关。文件账号的连接按账号缓存——后端 `file_connect` 对同一账号返回同一个
      // 句柄：用户关掉连接中的标签后马上又点开同一账号时，新标签拿到的就是这个
      // 句柄，立即关会让新标签握着一个已关闭的连接。所以延迟几秒再关，届时已被
      // 别的标签持有就不关。
      if (isSftpTarget) {
        await closeConn(true, connId);
      } else {
        setTimeout(() => {
          if (!tabs.value.some((t) => t.connId === connId)) {
            void closeConn(false, connId);
          }
        }, CANCELLED_CONNECT_CLOSE_DELAY_MS);
      }
      return;
    }
    tab.connId = connId;
    tab.status = "connected";
  }

  /** 关闭一条后端连接（best-effort：连接已死时关闭失败属正常）。 */
  async function closeConn(isSftpConn: boolean, id: string) {
    if (!id) return;
    if (isSftpConn) await sftpClose(id).catch(() => {});
    else await fileDisconnect(id).catch(() => {});
  }

  /** 断开标签的连接并清空句柄。 */
  async function release(tab: FileTab) {
    const id = tab.connId;
    tab.connId = "";
    await closeConn(tab.protocol === "sftp", id);
  }

  /**
   * 打开一个目标的传输标签。
   *
   * 同一目标已开标签时直接激活（不重复建连），已断开 / 失败的重连；否则建占位
   * 标签并连接，首次连接失败移除占位标签并 re-throw（由调用方提示）。
   */
  async function open(kind: FileTargetKind, id: string) {
    const targetKey = fileTargetKey(kind, id);
    const existed = tabs.value.find((t) => t.targetKey === targetKey);
    if (existed) {
      activeId.value = existed.id;
      if (existed.status === "disconnected" || existed.status === "error") {
        await establish(existed);
      }
      return;
    }
    // reactive 化后再 push（与 terminals / desktopTabs 同理：raw 对象的属性赋值
    // 不触发响应，TabBar 状态点会滞留到下一次数组变更）。
    const { name, protocol } = describe(kind, id);
    const tab = reactive<FileTab>({
      id: crypto.randomUUID(),
      targetKey,
      target: { kind, id },
      name,
      protocol,
      status: "connecting",
      error: null,
      connId: "",
      activeTransfers: 0,
    });
    tabs.value.push(tab);
    activeId.value = tab.id;
    try {
      await establish(tab);
    } catch (e) {
      const idx = tabs.value.indexOf(tab);
      if (idx >= 0) tabs.value.splice(idx, 1);
      if (activeId.value === tab.id) {
        activeId.value = tabs.value[idx - 1]?.id ?? tabs.value[idx]?.id ?? null;
      }
      throw e;
    }
  }

  /** 重连：已连接或正在连接的标签不动。 */
  async function reconnect(key: string) {
    const tab = find(key);
    if (!tab || tab.status === "connected" || tab.status === "connecting") return;
    await establish(tab);
  }

  /** 断开标签的连接（标签保留，可重连）。 */
  async function disconnect(key: string) {
    const tab = find(key);
    if (!tab) return;
    await release(tab);
    tab.status = "disconnected";
  }

  /** 关闭标签。返回是否找到并移除了目标（找不到由调用方提示）。 */
  async function close(key: string): Promise<boolean> {
    const idx = tabs.value.findIndex((t) => t.id === key);
    if (idx < 0) return false;
    const [removed] = tabs.value.splice(idx, 1);
    if (activeId.value === removed.id) {
      // 左邻优先（与其它标签栏一致；新标签追加在右侧）。
      activeId.value = tabs.value[idx - 1]?.id ?? tabs.value[idx]?.id ?? null;
    }
    await release(removed);
    return true;
  }

  /** 关闭除指定标签外的所有标签。 */
  async function closeOthers(key: string) {
    if (!find(key)) return;
    const rest = tabs.value.filter((t) => t.id !== key);
    tabs.value = tabs.value.filter((t) => t.id === key);
    activeId.value = key;
    await Promise.all(rest.map(release));
  }

  /** 关闭所有标签（页面销毁时静默调用）。 */
  async function closeAll() {
    const all = tabs.value.slice();
    tabs.value = [];
    activeId.value = null;
    await Promise.all(all.map(release));
  }

  /** 关闭某个目标的全部标签（目标对应的会话 / 账号被删除时调用）。 */
  async function closeByTarget(kind: FileTargetKind, id: string) {
    const targetKey = fileTargetKey(kind, id);
    const matches = tabs.value.filter((t) => t.targetKey === targetKey);
    if (!matches.length) return;
    for (const t of matches) await close(t.id);
  }

  function setActive(key: string) {
    if (find(key)) activeId.value = key;
  }

  /** 移动 tab（拖拽排序）：把 fromKey 移到 toKey 之前 / 之后。 */
  function moveTab(fromKey: string, toKey: string, before: boolean) {
    const from = tabs.value.findIndex((t) => t.id === fromKey);
    const to = tabs.value.findIndex((t) => t.id === toKey);
    if (from < 0 || to < 0 || from === to) return;
    const [tab] = tabs.value.splice(from, 1);
    const idx = tabs.value.findIndex((t) => t.id === toKey);
    tabs.value.splice(before ? idx : idx + 1, 0, tab);
  }

  function transferStarted(key: string) {
    const tab = find(key);
    if (tab) tab.activeTransfers += 1;
  }

  function transferEnded(key: string) {
    const tab = find(key);
    if (tab) tab.activeTransfers = Math.max(0, tab.activeTransfers - 1);
  }

  return {
    tabs,
    activeId,
    sidebarCollapsed,
    open,
    reconnect,
    disconnect,
    close,
    closeOthers,
    closeAll,
    closeByTarget,
    setActive,
    moveTab,
    transferStarted,
    transferEnded,
  };
});
