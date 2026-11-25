import { acceptHMRUpdate, defineStore } from "pinia";
import { computed, reactive, ref, watch } from "vue";
import * as localApi from "@/api/local";
import * as sessionApi from "@/api/session";
import * as terminalApi from "@/api/terminal";
import { AuthType, type Session } from "@/api/types";
import { useSettingsStore } from "@/stores/settings";
import { isAuthCancelled, isAuthError } from "@/utils/error";
import { bytesToBase64 } from "@/utils/binary";
import {
  type SplitDirection,
  type SplitNode,
  collectLeafIds,
  insertSubtree,
  removeLeafNode,
  replaceLeafId,
  splitLeafNode,
} from "@/utils/splitLayout";

/**
 * 单个分屏窗格的连接状态（一个终端页签内可拆分出多个窗格，各自持有
 * 独立的后端终端实例 instanceId）。
 */
export interface TerminalPaneState {
  /** 稳定窗格 id（创建时生成，永不变化；重连只更换 instanceId）。 */
  id: string;
  /**
   * 该窗格所属的会话配置。常规同一页签内全部窗格共享 `tab.session`；
   * 把其它页签拖拽合并进来后，窗格可能属于不同会话（重连/启动脚本/协议
   * 判断都必须按窗格自己的会话处理，不能读 tab.session）。
   */
  session: Session;
  /** 后端终端实例 id（重连会更换）。 */
  instanceId: string;
  /** 是否正在连接中。 */
  connecting: boolean;
  /** 最近一次错误（连接/写入失败）。 */
  error: string | null;
  /** 连接是否已断开（用于显示重连按钮）。 */
  disconnected: boolean;
  /** 用户已手动关闭断开覆盖层（保持断开状态，标签右键「连接」仍可用）。 */
  overlayDismissed: boolean;
  /** 是否正在重连中。 */
  reconnecting: boolean;
}

/**
 * 打开的终端 Tab。
 *
 * 每个 tab 绑定一个会话配置，内容区为**分屏窗格树**（`layout` 引用
 * `panes` 中的窗格；未拆分时恒为单叶子）。Tab 关闭时断开全部窗格的
 * 后端实例。桌面会话（VNC/RDP）在桌面页由 desktopTabs store 管理，
 * 不经过本 store。
 *
 * 同一列表也承载**服务器监控页签**（`kind = "monitor"`，见 [`openMonitor`]）：
 * 监控不依赖终端实例，`panes` 恒为空数组。
 *
 * `instanceId / connecting / error / disconnected / reconnecting` 为**活动
 * 窗格的派生值**（getter）：供 TabBar / 工具栏 / AI / MCP 等历史调用方
 * 无改动兼容；窗格级状态请直接读写 `panes` 中对应对象。
 */
export class TerminalTab {
  /** 稳定 tab 标识（创建时生成，永不变化）。
   *
   * Workspace 的 pane 以它为 key：重连/手动认证成功换新 instanceId 时
   * pane 复用同一个 xterm 实例（scrollback 保留），只重绑数据流。 */
  id: string;
  /** 页签类型："terminal"（终端）| "monitor"（服务器监控，无后端终端实例）。 */
  kind: "terminal" | "monitor";
  /** 对应的会话配置。 */
  session: Session;
  /** 分屏窗格状态列表（监控页签为空数组）。 */
  panes: TerminalPaneState[] = [];
  /** 分屏布局树（叶子按 paneId 引用 panes；监控页签不使用）。 */
  layout: SplitNode = { type: "leaf", id: "" };
  /** 当前活动窗格 id（点击窗格 / 拆分 / 关闭窗格时切换）。 */
  activePaneId = "";
  /** 最大化（聚焦展示）中的窗格 id；null = 正常分屏布局。 */
  zoomedPaneId: string | null = null;
  /** 用户重命名的页签标题（右键菜单「重命名」）；null = 用默认标题
   *  （终端=session.name，监控=`监控 · session.name`）。仅影响本页签的
   *  显示，不回写会话配置；复制页签不继承（新页签回到默认标题）。 */
  customTitle: string | null = null;

  /** 页签显示标题：重命名优先，否则回默认标题。
   *  TabBar / AI 绑定下拉 / 窗格头等所有展示页签名的地方统一用它，
   *  避免各自读 `session.name` 导致重命名不生效。 */
  get displayTitle(): string {
    return (
      this.customTitle ??
      (this.kind === "monitor" ? `监控 · ${this.session.name}` : this.session.name)
    );
  }

  constructor(init: {
    id: string;
    kind: "terminal" | "monitor";
    session: Session;
    panes?: TerminalPaneState[];
    layout?: SplitNode;
    activePaneId?: string;
  }) {
    this.id = init.id;
    this.kind = init.kind;
    this.session = init.session;
    if (init.panes) this.panes = init.panes;
    if (init.layout) this.layout = init.layout;
    if (init.activePaneId) this.activePaneId = init.activePaneId;
  }

  /** 活动窗格（activePaneId 失效时回退第一个）。 */
  get activePane(): TerminalPaneState | undefined {
    return this.panes.find((p) => p.id === this.activePaneId) ?? this.panes[0];
  }
  /** 活动窗格所属会话（页签内合并了其它会话的窗格时可能不同于 tab.session）。
   *  拆分/复制/占位符替换等"跟随当前焦点"的动作统一用它。 */
  get activeSession(): Session {
    return this.activePane?.session ?? this.session;
  }
  /** 活动窗格的后端终端实例 id（派生值，勿直接赋值——写 panes）。 */
  get instanceId(): string {
    return this.kind === "terminal" ? (this.activePane?.instanceId ?? "") : "";
  }
  /** 任一窗格连接中（页签状态点）。 */
  get connecting(): boolean {
    return this.kind === "terminal" && this.panes.some((p) => p.connecting);
  }
  /** 活动窗格的最近错误。 */
  get error(): string | null {
    return this.activePane?.error ?? null;
  }
  /** 活动窗格是否已断开。 */
  get disconnected(): boolean {
    return !!this.activePane?.disconnected;
  }
  /** 活动窗格是否重连中。 */
  get reconnecting(): boolean {
    return !!this.activePane?.reconnecting;
  }
}

/**
 * 认证失败后的手动认证状态（SshManualAuthDialog 弹窗驱动）。
 *
 * 连接失败为认证类错误（密码错误 / 服务器要求口令码等二次认证）时，保留对应
 * 窗格并置此状态：弹窗收集用户手动输入的密码/验证码，通过
 * `connectSessionWithManualAuth` 重试。重试仍为认证类错误时弹窗保持打开并展示
 * 错误，供用户继续尝试；成功或非认证类错误时关闭。
 */
export interface ManualAuthRequest {
  /** 对应的会话配置。 */
  session: Session;
  /** 保留的 tab（重试成功后原地更新窗格 instanceId，不重挂载终端）。 */
  tab: TerminalTab;
  /** 认证失败的窗格 id（重试成功后原地更新该窗格）。 */
  paneId: string;
  /** 最近一次重试的错误信息（认证类错误时展示在弹窗内）。 */
  error: string | null;
  /** 是否正在重试中（重试进行时仍可取消，见 [`cancelled`]）。 */
  busy: boolean;
  /** 用户已在重试进行中取消：invoke 返回后丢弃结果（连接成功则断开新实例）。 */
  cancelled: boolean;
}

export const useTerminalsStore = defineStore("terminals", () => {
  const tabs = ref<TerminalTab[]>([]);
  /** 当前活动页签 id（稳定 tab.id；终端与监控页签共用同一选中标识）。 */
  const activeTabId = ref<string | null>(null);
  /**
   * 当前活动**终端实例** id（派生值 = 活动页签的活动窗格实例）：
   * - 活动页签是终端 → 活动窗格的 instanceId（占位/连接中为空串）；
   * - 活动页签是监控页签 → null（无终端实例，AI / MCP 应视为"无可用终端"）。
   *
   * 供 AI 助手 / MFA / MCP 等按 instanceId 消费的调用方使用；Workspace 的
   * 内容区显隐请用 [`activeTabId`]（否则监控页签无法命中）。
   */
  const activeId = computed(() => {
    const t = tabs.value.find((x) => x.id === activeTabId.value);
    return t && t.kind === "terminal" ? t.instanceId : null;
  });
  const manualAuth = ref<ManualAuthRequest | null>(null);
  /** 广播输入开关：开启后任意窗格的按键同步到同页签其它已连接窗格。 */
  const broadcastInput = ref(false);

  /**
   * 工作区分屏布局：叶子引用页签 id——让多个终端页签同时显示在同一工作区。
   * 未分屏时只有一个叶子；页签内部的窗格分屏仍由各 tab.layout 维护，两层
   * 布局互不干扰。
   */
  const workspaceLayout = ref<SplitNode>({ type: "leaf", id: "" });
  /** 当前工作区可见的页签 id（按布局顺序）。 */
  const visibleTabIds = computed(() => collectLeafIds(workspaceLayout.value));

  // 页签被移除（含 open/clone 失败等直接 splice 的路径）时清理布局中的
  // 悬空叶子；布局清空后回落到活动页签/第一个页签，避免工作区空白。
  watch(
    () => tabs.value.map((t) => t.id).join("\n"),
    () => {
      const valid = new Set(tabs.value.map((t) => t.id));
      let layout = workspaceLayout.value;
      let changed = false;
      for (const id of collectLeafIds(layout)) {
        if (!id || valid.has(id)) continue;
        const next = removeLeafNode(layout, id);
        layout = next ?? { type: "leaf", id: "" };
        changed = true;
      }
      if (collectLeafIds(layout).every((id) => !id)) {
        const fallback =
          activeTabId.value && valid.has(activeTabId.value)
            ? activeTabId.value
            : tabs.value[0]?.id ?? "";
        layout = { type: "leaf", id: fallback };
        changed = true;
      }
      if (changed) workspaceLayout.value = layout;
    },
    { flush: "sync" },
  );

  // 激活页签时保证它在工作区可见：已可见则只切焦点；隐藏页签替换当前
  // 活动叶子（保留其它分屏），没有活动叶子则作为唯一面板显示。
  watch(activeTabId, (newId, oldId) => {
    if (!newId) return;
    const leaves = collectLeafIds(workspaceLayout.value);
    if (leaves.includes(newId)) return;
    if (oldId && leaves.includes(oldId)) {
      workspaceLayout.value = replaceLeafId(workspaceLayout.value, oldId, newId);
    } else {
      workspaceLayout.value = { type: "leaf", id: newId };
    }
  });

  /**
   * 直接移除占位页签（连接取消/失败）后的活动页签回退。
   *
   * 优先回到分屏中仍可见的页签：否则 activeTabId 指向一个隐藏页签时，
   * activeTabId watcher 会把布局折成单个面板，已有分屏会意外丢失。
   */
  function fallbackActiveAfterRemoval(removedId: string) {
    if (activeTabId.value !== removedId) return;
    const visible = visibleTabIds.value.filter((id) => !!id);
    activeTabId.value = visible[0] ?? tabs.value[0]?.id ?? null;
  }

  /** 生成稳定 tab id（与消息 id 同款格式，防碰撞）。 */
  function genTabId() {
    return `t-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
  }

  /** 生成稳定窗格 id。 */
  function genPaneId() {
    return `p-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
  }

  /** 新建连接中的窗格状态（携带所属会话，供合并/重连按窗格会话处理）。 */
  function makePane(session: Session): TerminalPaneState {
    return {
      id: genPaneId(),
      session,
      instanceId: "",
      connecting: true,
      error: null,
      disconnected: false,
      overlayDismissed: false,
      reconnecting: false,
    };
  }

  /**
   * 新建终端页签（单窗格）。
   *
   * reactive 化后再 push：后续 pane.instanceId/connecting 等赋值走代理，
   * 才能触发视图更新（直接持有 raw 对象赋值不经过 Proxy、不触发响应）。
   * 返回的 pane 是 reactive 视图（tab.panes[0]），后续闭包内安全赋值。
   */
  function newTerminalTab(session: Session): { tab: TerminalTab; pane: TerminalPaneState } {
    const pane = makePane(session);
    const tab = reactive(
      new TerminalTab({
        id: genTabId(),
        kind: "terminal",
        session,
        panes: [pane],
        layout: { type: "leaf", id: pane.id },
        activePaneId: pane.id,
      }),
    );
    return { tab, pane: tab.panes[0] };
  }

  /** 新建监控页签（无窗格）。 */
  function newMonitorTab(session: Session): TerminalTab {
    return reactive(new TerminalTab({ id: genTabId(), kind: "monitor", session }));
  }

  /** 按后端实例 id 查找窗格（跨页签；terminal:closed / 重连等入口）。 */
  function findPaneByInstance(
    instanceId: string,
  ): { tab: TerminalTab; pane: TerminalPaneState } | undefined {
    if (!instanceId) return undefined;
    for (const t of tabs.value) {
      const pane = t.panes.find((p) => p.instanceId === instanceId);
      if (pane) return { tab: t, pane };
    }
    return undefined;
  }

  /**
   * 打开一个新终端 tab 并连接。
   *
   * @returns 是否连接成功；认证失败时返回 `false`（tab 保留显示错误，并弹出
   * 手动认证框），调用方不要提示"已连接"。
   */
  async function open(session: Session): Promise<boolean> {
    // 同一会话已有"单窗格占位/认证失败"tab 时先移除，避免 v-for key 冲突
    // （tab.instanceId || tab.session.id）与重复连接；若其手动认证弹窗
    // 还开着则一并关闭。
    // **只匹配单窗格且未连接成功的终端 tab**：`t.instanceId` 现在是活动窗格
    // 的派生值——多窗格页签（活动窗格连接中/认证失败）命中会误删整个页签且
    // 不断开兄弟窗格（幽灵连接）；监控页签 instanceId 恒空，同样不能命中
    // （否则打开终端会静默关掉同会话的监控页签）。
    const stale = tabs.value.find(
      (t) =>
        t.kind === "terminal" &&
        t.panes.length === 1 &&
        !t.panes[0].instanceId &&
        // 按窗格自己的会话匹配：合并过其它页签的窗格里，tab.session 可能
        // 已不是该唯一窗格的会话。
        t.panes[0].session.id === session.id
    );
    if (stale) {
      const si = tabs.value.indexOf(stale);
      if (si >= 0) {
        tabs.value.splice(si, 1);
        if (manualAuth.value?.tab === stale) manualAuth.value = null;
      }
    }
    const { tab, pane } = newTerminalTab(session);
    tabs.value.push(tab);
    activeTabId.value = tab.id;

    try {
      const instanceId = await sessionApi.connectSession(session.id);
      // 连接期间 tab 可能已被用户关闭（TabBar 用稳定 tab.id 关闭占位
      // tab，close 已移除它）。此时新实例在后端已经注册成功，必须立即断开，
      // 否则泄漏一个无人管理的幽灵连接。
      if (!tabs.value.includes(tab)) {
        try {
          await sessionApi.disconnectSession(instanceId);
        } catch {
          /* 忽略清理错误 */
        }
        throw new Error("连接已取消（终端已关闭）");
      }
      pane.instanceId = instanceId;
      // 连接成功回到该页签（连接期间用户可能已切走；与旧行为一致，
      // 避免"点了连接却停在别的页签"）。
      activeTabId.value = tab.id;
      // 启动脚本：连接成功后自动执行（此前该字段只有存储/编辑 UI，
      // 从未被执行——用户填了脚本却静默无效）。
      runStartupScript(instanceId, session.startupScript);
      // 记录最近成功连接的会话（供 Ctrl+T 快速重连 / 侧栏"最近"列表）。
      const settings = useSettingsStore();
      settings.recordRecentSession(session.id);
      void settings.save().catch(() => {});
      return true;
    } catch (e) {
      pane.error = String(e);
      if (isAuthError(e)) {
        // 用户在二次认证弹窗点「取消」= 明确放弃本次连接：移除占位 tab 恢复
        // 原状，**不**再自动弹手动认证框——挑战弹窗关闭动画尚未结束时立即
        // 再弹一个 Dialog，Element Plus 遮罩/焦点陷阱清理交错会残留，导致
        // 后续页面点击失效。用户想重试可从会话树再次连接。
        if (isAuthCancelled(e)) {
          const idx = tabs.value.indexOf(tab);
          if (idx >= 0) tabs.value.splice(idx, 1);
          if (manualAuth.value?.tab === tab) manualAuth.value = null;
          fallbackActiveAfterRemoval(tab.id);
          return false;
        }
        // 认证失败（密码错误 / 服务器要求口令码等二次认证）：保留 tab 显示
        // 错误，并弹出手动认证框让用户输入凭据重试。不向上抛错——弹窗本身
        // 就是失败反馈，避免调用方（SessionSidebar）再弹"连接失败"提示；
        // 返回 false 防止误弹"已连接"。
        pane.connecting = false;
        manualAuth.value = {
          session,
          tab,
          paneId: pane.id,
          error: null,
          busy: false,
          cancelled: false,
        };
        return false;
      }
      const idx = tabs.value.indexOf(tab);
      if (idx >= 0) tabs.value.splice(idx, 1);
      fallbackActiveAfterRemoval(tab.id);
      throw e;
    } finally {
      pane.connecting = false;
    }
  }

  /**
   * 「复制 SSH 通道」：在一个已连接的 SSH 终端 tab 的**同一条已认证**
   * 连接上开新 channel，不重新认证（二次认证服务器无需再输口令码）。
   *
   * 源不是已连接的 SSH（Telnet/本地/占位/已断开）或克隆失败时，回退
   * `open()` 全量重连（重新认证，可能再次要求口令码）。
   * 「复制」（新开一条独立连接的标签页）直接用 `open()`，不走本函数。
   *
   * @returns 是否连接成功（语义与 open 一致）。
   */
  async function cloneChannel(source: TerminalTab): Promise<boolean> {
    // 以活动窗格的会话为准：页签合并后活动窗格可能来自其它会话，克隆
    // 通道必须选同一会话的已连接窗格（跨会话克隆会连到错误的主机）。
    const session = source.activeSession;
    const srcPane = source.panes.find(
      (p) => p.session.id === session.id && !!p.instanceId && !p.disconnected
    );
    if (session.protocol !== "ssh" || !srcPane) {
      return open(session);
    }
    const { tab, pane } = newTerminalTab(session);
    tabs.value.push(tab);
    activeTabId.value = tab.id;

    // 用户在克隆完成前关闭占位 tab 的标记：该场景是"放弃"，不能落入
    // catch 的回退分支（否则会无视用户取消、强行重新 open 一条新连接）。
    let userCancelled = false;

    try {
      const instanceId = await sessionApi.cloneTerminalSession(srcPane.instanceId);
      // 克隆期间 tab 可能已被用户关闭：新实例在后端已注册成功，立即断开，
      // 避免幽灵连接。
      if (!tabs.value.includes(tab)) {
        try {
          await sessionApi.disconnectSession(instanceId);
        } catch {
          /* 忽略清理错误 */
        }
        userCancelled = true;
        throw new Error("连接已取消（终端已关闭）");
      }
      pane.instanceId = instanceId;
      activeTabId.value = tab.id;
      // 与 open() 行为一致：执行启动脚本 + 记录最近会话。
      runStartupScript(instanceId, session.startupScript);
      const settings = useSettingsStore();
      settings.recordRecentSession(session.id);
      void settings.save().catch(() => {});
      return true;
    } catch {
      if (userCancelled) {
        // 用户已放弃：移除占位 tab 后直接结束，不再回退重连。
        const idx = tabs.value.indexOf(tab);
        if (idx >= 0) tabs.value.splice(idx, 1);
        fallbackActiveAfterRemoval(tab.id);
        return false;
      }
      // 克隆失败（源刚好断开 / 服务器限制多开 channel 等）：移除占位 tab，
      // 回退全量重连（open 会重建占位 tab；认证失败走手动认证弹窗）。
      const idx = tabs.value.indexOf(tab);
      if (idx >= 0) tabs.value.splice(idx, 1);
      if (manualAuth.value?.tab === tab) manualAuth.value = null;
      fallbackActiveAfterRemoval(tab.id);
      return open(session);
    } finally {
      pane.connecting = false;
    }
  }

  /** 标记某窗格已断开（由 TerminalPane 的 closed 事件触发）。 */
  function markDisconnected(instanceId: string) {
    const hit = findPaneByInstance(instanceId);
    if (!hit) return;
    // 新的断开（此前是连接状态）重新展示覆盖层；已断开时（主动断开、
    // 重复 closed 事件）尊重用户手动关闭覆盖层的选择。
    if (!hit.pane.disconnected) hit.pane.overlayDismissed = false;
    hit.pane.disconnected = true;
  }

  /** 断开 tab 全部窗格的后端终端实例（best-effort，已断开/不存在则忽略）。 */
  async function stopBackend(tab: TerminalTab) {
    for (const p of tab.panes) {
      if (!p.instanceId) continue;
      try {
        await sessionApi.disconnectSession(p.instanceId);
      } catch {
        /* 已断开或已被 close() 清理，忽略 */
      }
    }
  }

  /**
   * 断开页签的全部终端连接（页签与窗格保留，供之后重连）。
   *
   * 与 close 不同：不移除页签、不清空窗格；pane.instanceId 保留，重连流程
   * 会对旧实例做 best-effort 断开后重连。
   *
   * 主动断开是用户明确意图：同步置 disconnected + overlayDismissed，
   * **不弹**"连接已断开"覆盖层（否则刚点完断开就被一块遮罩挡住终端），
   * 重连入口保留在标签右键「连接」。同步置位也保证随后到达的
   * terminal:closed 事件不会把覆盖层重新打开。
   */
  async function disconnectTab(tab: TerminalTab) {
    if (tab.kind !== "terminal") return;
    const targets = tab.panes.filter((p) => !!p.instanceId && !p.disconnected);
    for (const pane of targets) {
      pane.disconnected = true;
      pane.overlayDismissed = true;
    }
    await Promise.all(
      targets.map(async (pane) => {
        try {
          await sessionApi.disconnectSession(pane.instanceId);
        } catch {
          /* 已断开或已被清理，忽略 */
        }
      })
    );
  }


  /**
   * 执行会话配置的启动脚本（连接成功后调用）。
   *
   * 直接写入 PTY：tty 的输入队列会保留字节，shell 完成初始化（读取
   * profile/banner）后按序消费，无需轮询提示符。末尾追加 CR 触发执行。
   */
  function runStartupScript(instanceId: string, script: string | null | undefined) {
    const cmd = script?.trim();
    if (!cmd || !instanceId) return;
    const b64 = bytesToBase64(new TextEncoder().encode(cmd + "\r"));
    terminalApi.terminalWrite(instanceId, b64).catch(() => {
      /* 连接瞬间断开等：脚本执行失败不阻断会话 */
    });
  }

  /** 合成占位会话（不来自 DB，仅承载 tab 展示信息）。
   *
   * 本地终端的 id 也必须唯一：它是 TabBar 复合键（instanceId || session.id）
   * 在连接期间的取值——两个本地终端同时连接中若 id 都是空串，会出现 v-for
   * key 冲突，且 close("")/setActive("") 会命中第一个占位 tab（关错/切错）。 */
  function placeholderSession(
    protocol: Session["protocol"],
    name: string,
    host: string,
    port: number,
  ): Session {
    return {
      id: `local-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
      name,
      groupId: null,
      host,
      port,
      username: "",
      authType: AuthType.Password,
      credentialId: null,
      keyPath: null,
      jumpSessionId: null,
      startupScript: null,
      tags: null,
      color: null,
      sortOrder: 0,
      createdAt: "",
      updatedAt: "",
      protocol,
    };
  }

  /** 本地终端的合成占位会话。 */
  function localPlaceholderSession(): Session {
    return placeholderSession("local", "本地终端", "localhost", 0);
  }

  /**
   * 打开一个本地终端标签页（cmd / PowerShell / Git Bash）。
   *
   * 本地终端不关联会话配置：用合成的占位 Session（protocol="local"）承载 tab，
   * 且不记录最近会话（Ctrl+T 快速重连仅针对远程会话）。其余流程与 open() 一致
   * （占位 tab、连接期间关闭则回收后端幽灵实例、失败移除 tab 并 re-throw）。
   */
  async function openLocal(shell?: string) {
    const { tab, pane } = newTerminalTab(localPlaceholderSession());
    tabs.value.push(tab);
    activeTabId.value = tab.id;

    try {
      const instanceId = await localApi.connectLocalTerminal(shell);
      // 连接期间 tab 可能已被用户关闭（TabBar 用稳定 tab.id 关闭占位
      // tab，close 已移除它）。此时新实例在后端已经注册成功，必须立即断开，
      // 否则泄漏一个无人管理的幽灵连接。
      if (!tabs.value.includes(tab)) {
        try {
          await sessionApi.disconnectSession(instanceId);
        } catch {
          /* 忽略清理错误 */
        }
        throw new Error("连接已取消（终端已关闭）");
      }
      pane.instanceId = instanceId;
      activeTabId.value = tab.id;
    } catch (e) {
      pane.error = String(e);
      const idx = tabs.value.indexOf(tab);
      if (idx >= 0) tabs.value.splice(idx, 1);
      fallbackActiveAfterRemoval(tab.id);
      throw e;
    } finally {
      pane.connecting = false;
    }
  }

  /**
   * 处理后端 terminal:closed 事件：标记对应窗格断开，并 best-effort 断开
   * 后端实例。
   *
   * 远端断开连接后，后端只是 reader 任务退出，`state.terminals` 里的 session
   * 仍驻留（供"重连"用）。若用户从不重连也不关 tab，后端实例会一直挂着。
   * 这里顺手断开：重连流程本身会先断开旧实例（404 会被忽略），无副作用。
   */
  async function handleTerminalClosed(instanceId: string) {
    markDisconnected(instanceId);
    const hit = findPaneByInstance(instanceId);
    if (hit) {
      try {
        await sessionApi.disconnectSession(instanceId);
      } catch {
        /* 已断开或已被清理，忽略 */
      }
    }
  }

  /**
   * 重连已断开的终端窗格。
   *
   * best-effort 断开旧实例 → 用同一会话配置重新连接 → 原地更新窗格的
   * instanceId。窗格以稳定 pane id 为 key，instanceId 更新只会触发 pane 内部
   * 重绑数据流（见 TerminalPane 的 instanceId watch）——**xterm 实例与
   * scrollback 完整保留**，不再有"重连丢回滚"的代价。
   * 连接等待期间窗格/tab 被关闭则断开新实例并放弃重连（见函数体内检查）。
   */
  async function reconnect(instanceId: string) {
    const hit = findPaneByInstance(instanceId);
    if (!hit || hit.pane.reconnecting) return;
    const { tab, pane } = hit;
    // 合并页签后窗格可能来自其它会话：重连必须按窗格自己的会话（协议/
    // 配置 id/启动脚本），不能读 tab.session。
    const session = pane.session;
    // 用户已发起连接：重新展示覆盖层（进度/失败原因都在这里反馈）。
    pane.overlayDismissed = false;
    pane.reconnecting = true;
    try {
      // 清理旧的后端实例（可能已死，best-effort）。**不等待**：旧实例在
      // 后端 map 中已被移除，关闭动作可能要等 channel/disconnect 超时
      //（数秒），等待会让"连接"看起来卡住；新连接与旧连接收尾可并行。
      try {
        if (pane.instanceId) {
          sessionApi.disconnectSession(pane.instanceId).catch(() => {
            /* 旧实例可能已断开/已被清理，忽略 */
          });
        }
      } catch {
        /* invoke 同步抛错（初始化异常）：忽略 */
      }
      const newId =
        session.protocol === "local"
          ? await localApi.connectLocalTerminal()
          : await sessionApi.connectSession(session.id);
      // 重连等待期间 tab/窗格可能已被关闭。此时 newId 在后端已注册成功但
      // 无人管理，必须立即断开并放弃本次重连，否则泄漏幽灵连接。
      if (!tabs.value.includes(tab) || !tab.panes.includes(pane)) {
        try {
          await sessionApi.disconnectSession(newId);
        } catch {
          /* 忽略清理错误 */
        }
        return;
      }
      pane.instanceId = newId;
      pane.disconnected = false;
      pane.error = null;
      tab.activePaneId = pane.id;
      activeTabId.value = tab.id;
      // 重连后同样执行启动脚本（与首次连接行为一致）。
      runStartupScript(newId, session.startupScript);
    } catch (e) {
      pane.error = String(e);
      // 连接失败：即使重试期间手动关过覆盖层，也要把失败原因展示出来。
      pane.overlayDismissed = false;
      if (isAuthError(e)) {
        // 用户在二次认证弹窗点「取消」：保持断开状态即可，不弹手动认证框
        // （理由同 open 的取消分支——避免快速关/开 Dialog 的遮罩残留）。
        if (isAuthCancelled(e)) return;
        // 认证失败：保持断开状态，弹手动认证框让用户输入凭据重试。
        manualAuth.value = {
          session,
          tab,
          paneId: pane.id,
          error: null,
          busy: false,
          cancelled: false,
        };
        return;
      }
      throw e;
    } finally {
      pane.reconnecting = false;
    }
  }

  // --- 分屏窗格操作 -------------------------------------------------------

  /**
   * 拆分指定窗格（缺省为活动窗格）：在指定方向（row=左右 / col=上下）新增
   * 一个窗格并连接。`before` 控制新窗格放在目标窗格的左/上侧。
   *
   * 新窗格连接策略：SSH 且存在同会话已连接窗格 → 克隆通道（同一条已认证
   * 连接开新 channel，免重认证，二次认证服务器无需再输口令码），克隆失败
   * 回退全量重连；本地终端 → 新开本地 Shell；其余（Telnet 等）→ 全量连接。
   * 认证失败保留窗格弹手动认证框；用户取消则移除窗格恢复布局；其它错误
   * 保留窗格展示错误（可关闭窗格重试），不整页弹错。
   */
  async function splitPane(
    tab: TerminalTab,
    dir: SplitDirection,
    targetPaneId?: string,
    before = false,
  ) {
    if (tab.kind !== "terminal") return;
    const source =
      (targetPaneId
        ? tab.panes.find((p) => p.id === targetPaneId)
        : undefined) ?? tab.activePane;
    if (!source) return;
    // 拖拽落点可能不是当前活动窗格：先切活动，后续工具栏/焦点跟随新窗格。
    tab.activePaneId = source.id;
    // 最大化状态下先还原，避免新窗格落在被隐藏的区域。
    if (tab.zoomedPaneId) tab.zoomedPaneId = null;
    const session = source.session;
    const pane = makePane(session);
    tab.panes.push(pane);
    tab.layout = splitLeafNode(tab.layout, source.id, dir, pane.id, before);
    tab.activePaneId = pane.id;

    try {
      // 供克隆的已连接窗格：必须属于同一会话（跨会话实例连的是别的主机）。
      const donor = tab.panes.find(
        (p) =>
          p !== pane &&
          p.session.id === session.id &&
          p.instanceId &&
          !p.disconnected
      );
      let instanceId: string;
      if (session.protocol === "local") {
        instanceId = await localApi.connectLocalTerminal();
      } else if (session.protocol === "ssh" && donor) {
        try {
          instanceId = await sessionApi.cloneTerminalSession(donor.instanceId);
        } catch {
          instanceId = await sessionApi.connectSession(session.id);
        }
      } else {
        instanceId = await sessionApi.connectSession(session.id);
      }
      // 拆分期间窗格/tab 被关闭：新实例在后端已注册成功，立即断开回收。
      if (!tabs.value.includes(tab) || !tab.panes.includes(pane)) {
        try {
          await sessionApi.disconnectSession(instanceId);
        } catch {
          /* 忽略清理错误 */
        }
        return;
      }
      pane.instanceId = instanceId;
      runStartupScript(instanceId, session.startupScript);
    } catch (e) {
      if (!tabs.value.includes(tab) || !tab.panes.includes(pane)) return;
      if (isAuthError(e)) {
        // 用户取消二次认证挑战：移除新窗格恢复原布局。
        if (isAuthCancelled(e)) {
          removePaneLocal(tab, pane.id);
          return;
        }
        pane.error = String(e);
        manualAuth.value = {
          session,
          tab,
          paneId: pane.id,
          error: null,
          busy: false,
          cancelled: false,
        };
        return;
      }
      // 非认证错误：保留窗格展示错误（窗格头部可关闭重试）。
      pane.error = String(e);
    } finally {
      pane.connecting = false;
    }
  }

  /**
   * 工作区拖拽分屏：把来源页签移到目标页签所在叶子的某一侧，让多个终端
   * 页在同一工作区同时显示（页签本身保持独立，不复制连接）。
   *
   * - source === target：不处理（拖自己不应凭空复制一份）。
   * - source 已在分屏中：先摘除原叶子再插入落点（移动位置，不是复制）。
   * - source 是隐藏页签：直接插入布局。
   *
   * @returns 是否完成移动。
   */
  function splitWorkspaceTab(
    sourceId: string,
    targetId: string,
    dir: SplitDirection,
    before = false,
  ): boolean {
    if (!sourceId || !targetId || sourceId === targetId) return false;
    if (!tabs.value.some((t) => t.id === sourceId)) return false;
    if (!tabs.value.some((t) => t.id === targetId)) return false;
    const leaves = collectLeafIds(workspaceLayout.value);
    // 目标必须是当前可见面板（拖拽落点来自可见窗格）。
    if (!leaves.includes(targetId)) return false;
    let layout = workspaceLayout.value;
    if (leaves.includes(sourceId)) {
      const withoutSource = removeLeafNode(layout, sourceId);
      if (!withoutSource) return false;
      layout = withoutSource;
    }
    workspaceLayout.value = insertSubtree(
      layout,
      targetId,
      dir,
      { type: "leaf", id: sourceId },
      before,
    );
    // 焦点跟随被移动的页签（此时它已在布局中，不会再触发替换逻辑）。
    activeTabId.value = sourceId;
    return true;
  }

  /** 把页签移出工作区分屏（不关闭终端；至少保留一个可见页签）。 */
  function removeTabFromWorkspace(tabId: string) {
    const leaves = collectLeafIds(workspaceLayout.value);
    if (leaves.length <= 1 || !leaves.includes(tabId)) return;
    const next = removeLeafNode(workspaceLayout.value, tabId);
    if (!next) return;
    const removedIdx = leaves.indexOf(tabId);
    workspaceLayout.value = next;
    if (activeTabId.value === tabId) {
      const remaining = collectLeafIds(next);
      // 焦点交给原位置附近的面板（夹在有效范围内）。
      const pos = Math.min(Math.max(removedIdx, 0), remaining.length - 1);
      activeTabId.value = remaining[pos] ?? remaining[0] ?? null;
    }
  }

  /** 从窗格列表与布局树中移除窗格（不断开后端实例，供内部复用）。 */
  function removePaneLocal(tab: TerminalTab, paneId: string) {
    const idx = tab.panes.findIndex((p) => p.id === paneId);
    if (idx < 0) return;
    tab.panes.splice(idx, 1);
    const next = removeLeafNode(tab.layout, paneId);
    if (next) tab.layout = next;
    if (tab.zoomedPaneId === paneId) tab.zoomedPaneId = null;
    // 窗格减少到单个时最大化态失去意义：清掉残留——否则单窗格页签头部常驻
    // （showHeader 条件含 zoomedPaneId），且 toggleZoomPane 的 length<2 守卫
    // 会把最大化卡死在无法还原的状态。
    if (tab.panes.length < 2) tab.zoomedPaneId = null;
    if (tab.activePaneId === paneId) tab.activePaneId = tab.panes[0]?.id ?? "";
    // 主会话的最后一个窗格被关闭（合并页签后可能还有其它会话的窗格）：
    // 页签以剩余窗格的会话为准，避免标题/复制/新建窗格仍指向已移除的会话。
    if (
      tab.panes.length > 0 &&
      !tab.panes.some((p) => p.session.id === tab.session.id)
    ) {
      tab.session = tab.panes[0].session;
    }
    if (manualAuth.value?.tab === tab && manualAuth.value.paneId === paneId) {
      manualAuth.value = null;
    }
  }

  /** 关闭指定窗格（最后一个窗格时关闭整个页签）。 */
  async function closePane(tab: TerminalTab, paneId: string) {
    if (tab.kind !== "terminal") return;
    const pane = tab.panes.find((p) => p.id === paneId);
    if (!pane) return;
    if (tab.panes.length <= 1) {
      await close(tab.id);
      return;
    }
    removePaneLocal(tab, paneId);
    if (pane.instanceId) {
      try {
        await sessionApi.disconnectSession(pane.instanceId);
      } catch {
        /* 已断开或已被清理，忽略 */
      }
    }
  }

  /** 激活窗格（点击窗格 / 快捷键导航时切换活动窗格）。 */
  function setActivePane(tab: TerminalTab, paneId: string) {
    if (tab.kind !== "terminal") return;
    if (tab.panes.some((p) => p.id === paneId)) tab.activePaneId = paneId;
  }

  /** 最大化/还原窗格（多窗格时可用；还原由同一开关翻转）。 */
  function toggleZoomPane(tab: TerminalTab, paneId: string) {
    if (tab.kind !== "terminal" || tab.panes.length < 2) return;
    tab.zoomedPaneId = tab.zoomedPaneId === paneId ? null : paneId;
  }

  /** 按布局顺序在窗格间导航（+1 = 下一个，-1 = 上一个，循环）。 */
  function focusPaneRelative(tab: TerminalTab, delta: 1 | -1) {
    if (tab.kind !== "terminal" || tab.panes.length < 2) return;
    const order = collectLeafIds(tab.layout);
    if (order.length < 2) return;
    const cur = Math.max(0, order.indexOf(tab.activePaneId));
    const next = order[(cur + delta + order.length) % order.length];
    if (!next) return;
    tab.activePaneId = next;
    // 最大化态下导航：视图跟随切到目标窗格。否则活动窗格会落到 display:none
    // 的隐藏窗格——键盘输入/工具栏/AI 全部作用于不可见终端。
    if (tab.zoomedPaneId) tab.zoomedPaneId = next;
  }

  /** 切换广播输入开关。 */
  function toggleBroadcast() {
    broadcastInput.value = !broadcastInput.value;
  }

  /**
   * 关闭 tab。返回是否找到并移除了目标（找不到由调用方提示）。
   *
   * key 优先为稳定 tab id（TabBar 现用它作键，同一会话多开时唯一）；
   * 也兼容 instanceId、session.id 或 TabBar 的复合键（instanceId || session.id）。
   *
   * **必须先匹配 tab.id**：复合键时代占位 tab 的键是 session.id，而同一
   * 会话多开（复制通道）时源 tab 的 session.id 相同——若 session.id 先于
   * 精确 id 匹配，关闭占位 tab 会命中源 tab（关错对象，两个 tab 一起失效）。
   * session.id 兜底仍保留：覆盖"连接完成的瞬间旧复合键落空"的竞态（见下）。
   */
  async function close(key: string): Promise<boolean> {
    const idx = tabs.value.findIndex(
      (t) =>
        t.id === key ||
        // 监控页签 instanceId 为空串：跳过模糊匹配，避免 key="" 时误命中。
        (t.kind === "terminal" && t.instanceId === key) ||
        (t.kind === "terminal" && (t.instanceId || t.session.id) === key) ||
        t.session.id === key
    );
    if (idx < 0) return false;
    // 关闭前记录分屏位置：关掉活动页签时优先由同一位置的面板接替焦点。
    const removedId = tabs.value[idx]?.id ?? "";
    const orderBefore = collectLeafIds(workspaceLayout.value);
    const removedLeafPos = orderBefore.indexOf(removedId);
    const wasActive = activeTabId.value === removedId;
    const [removed] = tabs.value.splice(idx, 1);
    // 弹窗引用的 tab 被关闭：一并关闭弹窗，避免指向已移除的 tab。
    if (manualAuth.value?.tab === removed) manualAuth.value = null;
    // 先切换活动页签再断开后端：连接断开可能耗时，UI 不应停在"无活动页签"
    // 的空窗期。
    if (wasActive) {
      const hadOtherVisible = orderBefore.some((id) => id && id !== removedId);
      const visibleAfter = collectLeafIds(workspaceLayout.value);
      if (hadOtherVisible && visibleAfter.length > 0) {
        // 分屏中还有其它页签：焦点交给原位置附近的面板（保持分屏形态）。
        const pos = Math.min(Math.max(removedLeafPos, 0), visibleAfter.length - 1);
        activeTabId.value = visibleAfter[pos] ?? visibleAfter[0] ?? null;
      } else {
        // 关掉的是唯一可见页签：回到左邻/右邻；activeTabId watcher 会把它
        // 设为唯一可见面板。激活**左邻**符合"关当前标签回到上一个"的预期。
        activeTabId.value = tabs.value[idx - 1]?.id ?? tabs.value[idx]?.id ?? null;
      }
    }
    await stopBackend(removed);
    return true;
  }

  /**
   * 从失败面板重新打开手动认证弹窗（tab 已存在于列表，连接未成功）。
   * 已有弹窗打开时忽略。paneId 指定认证失败的窗格；缺省取第一个未连接
   * 成功的窗格。
   */
  function openManualAuth(tab: TerminalTab, paneId?: string) {
    if (manualAuth.value) return;
    const pane =
      (paneId ? tab.panes.find((p) => p.id === paneId) : undefined) ??
      tab.panes.find((p) => !p.instanceId) ??
      tab.activePane;
    if (!pane || pane.instanceId) return;
    manualAuth.value = {
      session: pane.session,
      tab,
      paneId: pane.id,
      error: null,
      busy: false,
      cancelled: false,
    };
  }

  /**
   * 取消手动认证：关闭弹窗。tab 保留（面板上仍有"手动认证"按钮可重试）。
   *
   * 重试进行中（busy）也允许取消：立即关闭弹窗并标记 `cancelled`，重试的
   * invoke 返回后由 [`retryWithManualAuth`] 丢弃结果（连接成功则断开新实例，
   * 避免幽灵连接）。
   */
  function cancelManualAuth() {
    const req = manualAuth.value;
    if (!req) return;
    if (req.busy) req.cancelled = true;
    manualAuth.value = null;
  }

  /**
   * 使用手动输入的密码/验证码重试认证失败的连接（作用于认证失败的窗格）。
   *
   * 成功：原地更新窗格的 instanceId 并关闭弹窗（窗格复用同一 xterm 实例，
   * 重挂载属于已知代价）；失败且仍为认证类错误：弹窗保持打开并展示
   * 错误供用户继续尝试；其余错误（网络等）：关闭弹窗，错误展示在窗格。
   * 重试期间被取消（[`ManualAuthRequest::cancelled`]）或窗格被关闭时，丢弃
   * 本次结果（连接成功则断开新实例）。
   *
   * @returns 是否连接成功。
   */
  async function retryWithManualAuth(password: string, otp: string): Promise<boolean> {
    const req = manualAuth.value;
    if (!req || req.busy) return false;
    const { session, tab } = req;
    // 认证失败的窗格（tab/窗格可能在弹窗期间被用户关闭）。
    const pane = tab.panes.find((p) => p.id === req.paneId);
    if (!tabs.value.includes(tab) || !pane) {
      manualAuth.value = null;
      return false;
    }
    req.busy = true;
    req.error = null;
    try {
      const instanceId = await sessionApi.connectSessionWithManualAuth(
        session.id,
        password || null,
        otp || null,
      );
      // 重试期间被取消，或 tab/窗格被关闭：新实例已注册成功但无人管理，
      // 立即断开，避免幽灵连接。
      if (req.cancelled || !tabs.value.includes(tab) || !tab.panes.includes(pane)) {
        try {
          await sessionApi.disconnectSession(instanceId);
        } catch {
          /* 忽略清理错误 */
        }
        return false;
      }
      pane.instanceId = instanceId;
      pane.disconnected = false;
      pane.error = null;
      tab.activePaneId = pane.id;
      activeTabId.value = tab.id;
      runStartupScript(instanceId, session.startupScript);
      manualAuth.value = null;
      return true;
    } catch (e) {
      // 已取消：弹窗已关闭，错误不再展示。
      if (req.cancelled) return false;
      pane.error = String(e);
      if (isAuthError(e)) {
        // 认证类错误：弹窗保持打开，展示错误让用户继续尝试。
        req.error = String(e);
        return false;
      }
      manualAuth.value = null;
      return false;
    } finally {
      req.busy = false;
    }
  }

  /** 关闭某个会话配置对应的终端实例（删除会话配置时调用）。
   *
   *  常规页签整页关闭（含监控页签：会话配置已删除，监控也失去意义）。
   *  合并过其它页签的混合页签只移除属于该会话的窗格，保留其它会话的
   *  连接——否则删一个会话会连带断开无关的主机。 */
  async function closeBySessionId(sessionId: string) {
    for (const t of [...tabs.value]) {
      if (t.kind === "monitor") {
        if (t.session.id === sessionId) await close(t.id);
        continue;
      }
      const doomed = t.panes.filter((p) => p.session.id === sessionId);
      if (doomed.length === 0) continue;
      if (doomed.length === t.panes.length) {
        await close(t.id);
        continue;
      }
      for (const pane of doomed) {
        removePaneLocal(t, pane.id);
        if (pane.instanceId) {
          try {
            await sessionApi.disconnectSession(pane.instanceId);
          } catch {
            /* 已断开或已被清理，忽略 */
          }
        }
      }
    }
  }

  /**
   * 重命名页签（右键菜单「重命名」）。
   *
   * 仅改本页签的显示标题（customTitle），不动会话配置；空串/全空白视为
   * 清除重命名，恢复默认标题。页签是运行时状态（不持久化），重命名随
   * 页签关闭而消失。
   */
  function renameTab(tabId: string, title: string) {
    const t = tabs.value.find((x) => x.id === tabId);
    if (!t) return;
    t.customTitle = title.trim() || null;
  }

  /**
   * 激活 tab。
   *
   * key 优先为稳定 tab id（同 close 的说明——同一会话多开时 session.id /
   * 复合键有歧义，精确 id 必须最先匹配）；也兼容 instanceId、session.id
   * 与复合键（连接完成的瞬间旧 key 落空的竞态由 session.id 兜底消除）。
   */
  function setActive(key: string) {
    const tab = tabs.value.find(
      (t) =>
        t.id === key ||
        (t.kind === "terminal" && (t.instanceId || t.session.id) === key) ||
        (t.kind === "terminal" && t.instanceId === key) ||
        t.session.id === key
    );
    if (tab) activeTabId.value = tab.id;
  }

  /**
   * 打开服务器监控页签（仅 SSH 会话；监控面板自建 SSH 连接采集，与终端实例
   * 无关）。同一会话配置已开则直接激活，不重复开（多开同一台机器的监控没有
   * 意义，且会加倍占用连接）。
   *
   * 页签切到后台时监控继续采集（Workspace 用 v-show 常驻），关闭页签时
   * MonitorPanel 卸载即停止采集。
   */
  function openMonitor(session: Session) {
    const exist = tabs.value.find(
      (t) => t.kind === "monitor" && t.session.id === session.id
    );
    if (exist) {
      activeTabId.value = exist.id;
      return;
    }
    const tab = newMonitorTab(session);
    tabs.value.push(tab);
    activeTabId.value = tab.id;
  }

  /**
   * 移动 tab（拖拽排序）：把 fromKey 移到 toKey 之前/之后。
   * 拖拽中会连续触发，若目标已被移动过则按当前索引重算，保持跟手。
   * key 匹配优先稳定 tab.id（同 close 的说明），兼容复合键/instanceId/
   * session.id 兜底。
   */
  function moveTab(fromKey: string, toKey: string, before: boolean) {
    const match = (k: string) =>
      tabs.value.findIndex(
        (t) =>
          t.id === k ||
          (t.kind === "terminal" && t.instanceId === k) ||
          (t.kind === "terminal" && (t.instanceId || t.session.id) === k) ||
          t.session.id === k
      );
    const from = match(fromKey);
    const to = match(toKey);
    if (from < 0 || to < 0 || from === to) return;
    const [tab] = tabs.value.splice(from, 1);
    let idx = match(toKey);
    if (!before) idx += 1;
    tabs.value.splice(idx, 0, tab);
  }

  return {
    tabs,
    activeTabId,
    activeId,
    manualAuth,
    broadcastInput,
    workspaceLayout,
    visibleTabIds,
    open,
    cloneChannel,
    openLocal,
    openMonitor,
    close,
    closeBySessionId,
    setActive,
    renameTab,
    markDisconnected,
    handleTerminalClosed,
    disconnectTab,
    reconnect,
    moveTab,
    openManualAuth,
    cancelManualAuth,
    retryWithManualAuth,
    splitPane,
    splitWorkspaceTab,
    removeTabFromWorkspace,
    closePane,
    setActivePane,
    toggleZoomPane,
    focusPaneRelative,
    toggleBroadcast,
  };
});

// 开发态 HMR：Pinia 默认保留旧 store 实例，新增/修改的 action 不会生效
//（页面不整刷时表现为"新加的按钮点了没反应"）。显式接受更新，保留状态
// 的同时替换为新定义的 action。
if (import.meta.hot) {
  import.meta.hot.accept(acceptHMRUpdate(useTerminalsStore, import.meta.hot));
}
