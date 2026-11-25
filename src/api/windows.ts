// 多窗口：终端页签拖出为独立窗口（参考 Xshell）与跨窗口移动。
//
// 拖拽的落点判定与松手检测在后端（鼠标离开窗口后网页未必还收得到指针事件），
// 这里只封装命令与事件名。流程见后端 src/windows.rs 的模块注释。
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import type { TabSnapshot } from "./types";

/** 主窗口 label（tauri.conf.json 里配置的启动窗口）。 */
export const MAIN_WINDOW_LABEL = "main";

/** 当前窗口 label；非 Tauri 环境（浏览器里调试）按主窗口处理。 */
export function currentWindowLabel(): string {
  try {
    return getCurrentWindow().label;
  } catch {
    return MAIN_WINDOW_LABEL;
  }
}

/** 当前窗口是否主窗口（启动时创建的那个）：后台任务与"退出应用"只归它。 */
export function isMainWindow(): boolean {
  return currentWindowLabel() === MAIN_WINDOW_LABEL;
}

// --- 事件名（与后端 windows.rs 的常量一一对应） -----------------------------

/** 松手判定结果，发给拖拽的源窗口。payload: TabDragReleasePayload */
export const TAB_DRAG_RELEASE_EVENT = "tab-drag:release";
/** 后端终止了拖拽会话而没有判定落点（会话过期 / 超时兜底）：源窗口取消拖拽。 */
export const TAB_DRAG_CANCEL_EVENT = "tab-drag:cancel";
/** 拖拽经过本窗口，发给目标窗口。payload: TabDragTargetPayload */
export const TAB_DRAG_TARGET_EVENT = "tab-drag:target";
/** 其它窗口把页签拖到了本窗口。payload: TabAdoptPayload */
export const TAB_ADOPT_EVENT = "tab:adopt";
/** 设置已保存：本窗口的 settings store 是独立副本，需要重新加载。 */
export const SETTINGS_CHANGED_EVENT = "app:settings-changed";
/** 会话/分组配置有变更：重新加载会话树。payload: { deletedSessionId?: string } */
export const SESSIONS_CHANGED_EVENT = "app:sessions-changed";
/** 保险库被某个窗口锁定 / 解锁。 */
export const VAULT_LOCKED_EVENT = "app:vault-locked";
export const VAULT_UNLOCKED_EVENT = "app:vault-unlocked";
/** 即将退出整个应用：冲刷未落盘的状态。 */
export const EXIT_FLUSH_EVENT = "app:exit-flush";

// --- 类型 -------------------------------------------------------------------

/**
 * 页签在窗口外松手后的落点（后端判定）：
 * - `window`：落在另一个窗口上，x/y 是相对它客户区的逻辑坐标；
 * - `outside`：不在任何窗口上 → 新建窗口；
 * - `source`：实际落在源窗口内（只在网页侧丢失松手事件时出现）→ 取消。
 */
export type TabDropHit =
  | { kind: "window"; label: string; x: number; y: number; screenX: number; screenY: number }
  | { kind: "outside"; screenX: number; screenY: number }
  | { kind: "source" };

/** tab-drag:release 的 payload（后端 DragReleaseEvent）。 */
export interface TabDragReleasePayload {
  kind: "window" | "outside" | "source";
  label?: string | null;
  x?: number | null;
  y?: number | null;
  /** 指针的屏幕物理坐标（新建窗口时按它定位）。 */
  screenX: number;
  screenY: number;
}

/** tab-drag:target 的 payload（后端 DragTargetEvent）。 */
export interface TabDragTargetPayload {
  /** false = 指针已离开本窗口，清掉落点高亮。 */
  active: boolean;
  /** 指针相对本窗口客户区的逻辑坐标。 */
  x: number;
  y: number;
  /** 发起拖拽的窗口 label。 */
  source: string;
}

/** tab:adopt 的 payload（后端 TabAdoptEvent）。 */
export interface TabAdoptPayload {
  /** 接管成功后回 tabAdopted() 确认，来源窗口收到确认才移除本地页签。 */
  transferId: string;
  tabs: TabSnapshot[];
  /** 指针相对本窗口客户区的逻辑坐标。 */
  x: number;
  y: number;
  source: string;
}

/** 跟随指针的预览图像：canvas 渲染出的原始 RGBA（物理像素）。 */
export interface DragImagePayload {
  width: number;
  height: number;
  /** base64 编码的 RGBA 字节（width × height × 4）。 */
  rgba: string;
  /** 指针相对图像左上角的偏移（物理像素）。 */
  hotX: number;
  hotY: number;
}

/** 整个应用（所有窗口）仍在运行的会话数。 */
export interface ActiveSessions {
  terminals: number;
  monitors: number;
  db: number;
}

// --- 命令 -------------------------------------------------------------------

/**
 * 拖拽进入激活状态：后端开始跟踪鼠标位置与左键状态。
 *
 * @param mouse 是否鼠标拖拽。触屏/触控笔不改变系统左键状态，后端据此只做
 *              落点跟踪，松手由 tabDragRelease() 报告。
 */
export function tabDragBegin(
  image?: DragImagePayload | null,
  mouse = true,
): Promise<void> {
  return invoke<void>("tab_drag_begin", { image: image ?? null, mouse });
}

/** 网页侧已自行收尾（窗口内排序/分屏完成、取消）：结束跟踪。 */
export function tabDragEnd(): Promise<void> {
  return invoke<void>("tab_drag_end");
}

/** 网页侧在窗口外收到了松手：请后端立即判定落点（结果走 TAB_DRAG_RELEASE_EVENT）。 */
export function tabDragRelease(): Promise<void> {
  return invoke<void>("tab_drag_release");
}

/**
 * 把页签拆成独立窗口：在指针位置新建窗口，页签的连接不变。
 * 返回新窗口的 label。
 *
 * @param anchor 新窗口里哪个点（逻辑坐标）对齐指针——拖动的页签会成为新窗口的
 *              第一个页签，让指针仍落在它上面。
 */
export function tabDetach(
  tabs: TabSnapshot[],
  anchor: { x: number; y: number },
  screenX: number,
  screenY: number,
): Promise<string> {
  return invoke<string>("tab_detach", { tabs, anchor, screenX, screenY });
}

/**
 * 把页签并入另一个窗口。目标窗口确认接管后返回 true；false 表示它没有接管
 * （页面还没加载好 / 不在终端页），此时调用方必须保留本地页签。
 */
export function tabTransfer(
  tabs: TabSnapshot[],
  target: string,
  x: number,
  y: number,
): Promise<boolean> {
  return invoke<boolean>("tab_transfer", { tabs, target, x, y });
}

/** 目标窗口的网页已接管页签：通知来源窗口可以移除本地页签了。 */
export function tabAdopted(transferId: string): Promise<void> {
  return invoke<void>("tab_adopted", { transferId });
}

/** 接管拖来的页签后把键盘焦点交给本窗口：用户松手后会接着在这里操作。 */
export function focusCurrentWindow(): Promise<void> {
  return getCurrentWindow().setFocus();
}

/** 新窗口启动时取走属于自己的页签快照（只取一次；主窗口恒为空）。 */
export function windowTakeHandoff(): Promise<TabSnapshot[]> {
  return invoke<TabSnapshot[]>("window_take_handoff");
}

/** 所有窗口仍在运行的会话数（退出确认用）。 */
export function appActiveSessions(): Promise<ActiveSessions> {
  return invoke<ActiveSessions>("app_active_sessions");
}

/** 退出整个应用（所有窗口）。调用后进程随即结束，返回的 Promise 不保证兑现。 */
export function appExit(): Promise<void> {
  return invoke<void>("app_exit");
}
