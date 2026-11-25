<script setup lang="ts">
import { h, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { useRouter } from "vue-router";
import { ElButton, ElMessageBox, ElNotification } from "element-plus";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { listen } from "@tauri-apps/api/event";
import { useSettingsStore } from "@/stores/settings";
import { useUpdateStore } from "@/stores/update";
import { useTerminalsStore } from "@/stores/terminals";
import { useDbStore } from "@/stores/db";
import { useMcpStore } from "@/stores/mcp";
import { useVaultStore } from "@/stores/vault";
import { flushAllAiPersist } from "@/stores/ai";
import { trayIsActive } from "@/api/system";
import * as windowsApi from "@/api/windows";
import * as syncApi from "@/api/configSync";
import TitleBar from "@/components/TitleBar.vue";
import AboutDialog from "@/components/AboutDialog.vue";
import SshAuthPrompt from "@/components/SshAuthPrompt.vue";
import HostKeyPrompt from "@/components/HostKeyPrompt.vue";
import SshManualAuthDialog from "@/components/SshManualAuthDialog.vue";

const settings = useSettingsStore();
const updater = useUpdateStore();
const vaultStore = useVaultStore();

/** 关于对话框（标题栏关于按钮 / 更新通知"查看详情"打开）。 */
const aboutVisible = ref(false);

// --- 关闭确认状态 ---
/** 用户已确认退出（destroy 路径不再弹窗）。 */
let closeConfirmed = false;
/** 正在处理托盘菜单的「退出」（此时关闭窗口走真实退出，而非隐藏到托盘）。 */
let trayQuitRequested = false;
/** 关闭事件监听的反订阅函数。 */
let unlistenClose: (() => void) | null = null;
/** 托盘退出事件监听的反订阅函数。 */
let unlistenTrayQuit: (() => void) | null = null;

/** 反订阅函数（多窗口同步事件）。 */
const unlistensSync: (() => void)[] = [];

const router = useRouter();

/** 把会话数拼成确认框里的说明片段（为 0 的不出现）。 */
function sessionParts(
  terminals: number,
  monitors: number,
  db: number,
  files = 0,
): string[] {
  const parts: string[] = [];
  if (terminals > 0) parts.push(`${terminals} 个终端会话`);
  if (monitors > 0) parts.push(`${monitors} 个服务器监控`);
  if (db > 0) parts.push(`${db} 个数据库连接`);
  if (files > 0) parts.push(`${files} 个文件树`);
  return parts;
}

/** 本窗口仍在运行的会话（关闭附属窗口时只关心它自己持有的连接）。 */
function localSessionParts(): string[] {
  const terminals = useTerminalsStore();
  const db = useDbStore();
  // 终端页签排除已断开的；监控 / 文件树页签自建 SSH 连接，只要开着就占连接
  // （无"已断开"态，全部计入）。
  return sessionParts(
    terminals.tabs.filter((t) => t.kind === "terminal" && !t.disconnected).length,
    terminals.tabs.filter((t) => t.kind === "monitor").length,
    db.tabs.length,
    terminals.tabs.filter((t) => t.kind === "files").length,
  );
}

/** 整个应用（所有窗口）仍在运行的会话：主窗口的退出确认用。 */
async function globalSessionParts(): Promise<string[]> {
  const s = await windowsApi.appActiveSessions();
  // 文件树页签的 SFTP 连接不在后端的会话统计里，只能按本窗口的页签计
  // （附属窗口里的文件树页签不计入）。
  const files = useTerminalsStore().tabs.filter((t) => t.kind === "files").length;
  return sessionParts(s.terminals, s.monitors, s.db, files);
}

/**
 * 附属窗口关闭前释放它持有的连接。窗口销毁不会触发组件卸载钩子，必须显式
 * 关掉页签：终端页签断开后端实例，监控页签随组件卸载停止采集。附属窗口只有
 * 终端页（见 MainLayout），其它页面的连接只存在于主窗口。
 */
async function releaseWindowSessions() {
  const terminals = useTerminalsStore();
  const closing = [...terminals.tabs].map((t) => terminals.close(t.id));
  // 断开可能要等 channel 关闭超时，不让它拖住关窗。
  await Promise.race([
    Promise.allSettled(closing),
    new Promise<void>((resolve) => setTimeout(resolve, 1500)),
  ]);
}

/**
 * 退出：主窗口退出整个应用（其它窗口一并关闭）；附属窗口只销毁自己。
 * 调用前已冲刷过 AI 对话。
 */
async function quitScope(isMain: boolean) {
  if (isMain) {
    await windowsApi.appExit();
    return;
  }
  await releaseWindowSessions();
  await getCurrentWindow().destroy();
}

/** 应用主题到 documentElement（dark class 驱动 Element Plus 深色变量）。 */
function applyTheme(theme: string) {
  document.documentElement.classList.toggle("dark", theme === "dark");
}

// store 主题变化（设置页点"应用"、load 校正等）全局同步，单一事实源。
watch(
  () => settings.terminal.theme,
  (t) => applyTheme(t),
);

onMounted(async () => {
  // --- 关闭确认 / 关闭到托盘 -----------------------------------------------
  // 1. 主窗口开启「关闭到托盘」（默认）时：拦截关闭并隐藏窗口，连接与页面状态
  //    全部保留；真正退出走托盘菜单「退出 X-Term」。
  // 2. 隐藏前探测托盘是否真的可用（创建失败时退回普通关闭流程，避免窗口
  //    藏起来后无法唤出）。
  // 3. 关闭到托盘关闭时：有活动会话的弹确认框；无会话直接退出。
  // preventDefault 后窗口保持打开；确认后置 closeConfirmed（跳过 close-requested
  // 再触发，避免二次弹窗）。
  // 多窗口（页签拖出成独立窗口）：主窗口的"退出"是退出整个应用，确认框统计
  // **所有窗口**的会话；附属窗口只关闭自己，统计并释放它持有的连接。
  const appWindow = getCurrentWindow();
  const isMain = windowsApi.isMainWindow();
  unlistenClose = await appWindow.onCloseRequested(async (event) => {
    if (closeConfirmed) return;
    if (isMain && settings.closeToTray && !trayQuitRequested) {
      event.preventDefault();
      let trayReady = false;
      try {
        trayReady = await trayIsActive();
      } catch (e) {
        console.error("探测托盘状态失败，退回普通关闭流程:", e);
      }
      if (trayReady) {
        await appWindow.hide();
        return;
      }
    }
    // 主窗口按全局会话数确认（后端查询失败时退回本窗口计数）。
    const parts = isMain
      ? await globalSessionParts().catch(() => localSessionParts())
      : localSessionParts();
    if (parts.length === 0) {
      closeConfirmed = true;
      // 退出前冲刷 AI 对话的防抖写盘（否则最后 800ms 内的消息会丢）。
      await flushAiBeforeExit();
      await quitScope(isMain);
      return;
    }
    event.preventDefault();
    const action = isMain ? "退出" : "关闭";
    const consequence = isMain ? "退出将断开全部连接" : "关闭窗口将断开它们";
    try {
      await ElMessageBox.confirm(
        `仍有 ${parts.join("与")}在运行，${consequence}。确定${action}吗？`,
        isMain ? "退出确认" : "关闭窗口",
        { type: "warning", confirmButtonText: action, cancelButtonText: "取消" },
      );
      closeConfirmed = true;
      // 退出前冲刷 AI 对话的防抖写盘（否则最后 800ms 内的变更会丢）。
      await flushAiBeforeExit();
      await quitScope(isMain);
    } catch {
      /* 用户取消：窗口保持打开；下次关闭重新按「关闭到托盘」判断 */
      trayQuitRequested = false;
    }
  });

  // --- 托盘菜单「退出 X-Term」 ---------------------------------------------
  // 后端只转发事件，退出确认与 AI 对话落盘仍走上面的统一关闭流程。有活动
  // 会话时先把窗口还原，确认框才能被看到。事件只发给主窗口；会话数按所有窗口统计。
  unlistenTrayQuit = await listen("tray-quit-requested", async () => {
    trayQuitRequested = true;
    try {
      const parts = await globalSessionParts().catch(() => localSessionParts());
      if (parts.length > 0) {
        await appWindow.show();
        await appWindow.unminimize();
        await appWindow.setFocus();
      }
      await appWindow.close();
    } catch (e) {
      // 关闭失败（窗口异常）：复位标志，避免之后的关闭按钮跳过托盘逻辑。
      trayQuitRequested = false;
      console.error("托盘退出失败:", e);
    }
  });

  // 设置通常在 main.ts 挂载前已预热加载；这里兜底启动早期的失败场景并重试
  // （IPC/编译竞态偶发失败），避免整个会话一直用默认设置（如桌面连接方式
  // 误退回系统客户端）直到有人重新触发加载。
  for (let attempt = 0; attempt < 3 && !settings.loaded; attempt++) {
    try {
      await settings.load();
    } catch (e) {
      if (attempt < 2) {
        console.warn(`加载设置失败（第 ${attempt + 1} 次），稍后重试:`, e);
        await new Promise((r) => setTimeout(r, 500));
      } else {
        // 重试仍失败按默认值继续，避免页面停留在浅色/不可用。
        // （index.html 内联脚本已按上次主题缓存提前恢复，这里再做磁盘值校正。）
        console.error("加载设置失败:", e);
      }
    }
  }
  applyTheme(settings.terminal.theme);
  // 配置自动同步：启动时补跑一次，之后按设置里的间隔执行（未配置 / 保险库未解锁时自动跳过）。
  scheduleAutoSync();
  void runAutoSync();
  // vault 解锁门卫由 router 全局守卫负责（先于组件挂载执行），这里不再重复刷新。

  // --- 多窗口同步 -----------------------------------------------------------
  // 页签拖出成独立窗口后，每个窗口的 store 各自一份；后端在变更时广播，这里跟随。
  const track = (un: Promise<() => void>) =>
    un
      .then((fn) => unlistensSync.push(fn))
      .catch((e) => console.error("订阅窗口同步事件失败:", e));
  // 别的窗口保存了设置：重新加载，主题/字体/侧栏等即时生效。
  void track(
    listen(windowsApi.SETTINGS_CHANGED_EVENT, () => {
      void settings.load().catch(() => {});
    }),
  );
  // 别的窗口锁定 / 解锁了保险库：锁定是整个应用的锁定，本窗口同步页面状态。
  void track(
    listen(windowsApi.VAULT_LOCKED_EVENT, () => {
      vaultStore.unlocked = false;
      void router.replace("/unlock");
    }),
  );
  void track(
    listen(windowsApi.VAULT_UNLOCKED_EVENT, async () => {
      // 本窗口还停在解锁页时直接回主界面（发起解锁的窗口自己会导航）。
      if (vaultStore.unlocked) return;
      await vaultStore.refresh().catch(() => {});
      if (vaultStore.unlocked) void router.replace("/");
    }),
  );
  // 主窗口退出整个应用前：冲刷本窗口还没落盘的 AI 对话。
  void track(
    listen(windowsApi.EXIT_FLUSH_EVENT, () => {
      void flushAllAiPersist();
    }),
  );

  // --- 每天 12:00 定时检查更新（应用级任务：只在主窗口跑） ------------------
  // 启动补漏：今天已过 12 点且今天还没自动检查过（应用在 12 点后才开始运行），
  // 立即补一次检查；否则等今天的 12 点（或下一个 12 点）。
  if (isMain) {
    const now = new Date();
    const noonToday = new Date(now);
    noonToday.setHours(12, 0, 0, 0);
    if (now.getTime() >= noonToday.getTime() && localStorage.getItem(LAST_CHECK_KEY) !== todayKey()) {
      void autoCheckUpdate();
    }
    scheduleNextNoonCheck();
  }
});

// --- 每天 12:00 定时检查更新 ------------------------------------------------
// 调度方式：setTimeout 到下一个 12:00，触发后检查并重新调度次日；
// localStorage 记录最近一次自动检查日期，避免同一天重复提示（含启动补漏去重）。
const LAST_CHECK_KEY = "xterm.update.lastAutoCheckDate";

/** 今天的日期键（YYYY-M-D，仅用于同日去重，无需补零）。 */
function todayKey(): string {
  const d = new Date();
  return `${d.getFullYear()}-${d.getMonth() + 1}-${d.getDate()}`;
}

/** 自动检查发现新版本时弹出的提示（不自动关闭；可跳转关于对话框或跳过该版本）。 */
function notifyUpdateAvailable(version: string) {
  const n = ElNotification({
    title: "发现新版本",
    message: h("div", { style: "display:flex;flex-direction:column;gap:12px;" }, [
      h("div", `新版本 v${version} 已发布，建议更新到最新版本。`),
      h("div", { style: "display:flex;gap:8px;" }, [
        h(
          ElButton,
          {
            size: "small",
            type: "primary",
            onClick: () => {
              aboutVisible.value = true;
              n.close();
            },
          },
          () => "查看详情",
        ),
        h(
          ElButton,
          {
            size: "small",
            onClick: () => {
              updater.skip();
              n.close();
            },
          },
          () => "跳过此版本",
        ),
      ]),
    ]),
    type: "warning",
    duration: 0,
    position: "bottom-right",
  });
}

// --- 配置自动同步（间隔见 设置 → 配置同步） ---
let autoSyncTimer: number | null = null;
/** 进行中标志：上一次还没跑完（网络慢）时跳过本次，避免堆积。 */
let autoSyncRunning = false;

/** 自动同步一次：只在配置了仓库、开启了自动同步且保险库已解锁时执行，失败静默。 */
async function runAutoSync() {
  // 应用级任务：多窗口时只在主窗口跑，避免每个窗口各同步一份。
  if (!windowsApi.isMainWindow()) return;
  const sync = settings.configSync;
  if (autoSyncRunning || !sync.autoSyncMinutes || !sync.repoUrl || !vaultStore.unlocked) return;
  autoSyncRunning = true;
  try {
    const r = await syncApi.configSyncRun(false);
    if (r.pulled) {
      // 远端设置已落盘：刷新前端副本，否则之后一次保存设置会把旧值写回。
      await settings.load();
      await useMcpStore().loadAll();
    }
    if (r.pulled || r.pushed) {
      console.info(`[config-sync] 自动同步完成：拉取=${r.pulled} 推送=${r.pushed}`);
    }
  } catch (e) {
    console.warn("自动配置同步失败:", e);
  } finally {
    autoSyncRunning = false;
  }
}

/** 按当前设置重新调度定时器（间隔为 0 时清除）。只在主窗口调度（见 runAutoSync）。 */
function scheduleAutoSync() {
  if (autoSyncTimer !== null) window.clearInterval(autoSyncTimer);
  autoSyncTimer = null;
  if (!windowsApi.isMainWindow()) return;
  const minutes = settings.configSync.autoSyncMinutes;
  if (!minutes) return;
  autoSyncTimer = window.setInterval(() => void runAutoSync(), minutes * 60_000);
}

watch(
  () => settings.configSync.autoSyncMinutes,
  () => scheduleAutoSync(),
);
// 保险库在启动后才解锁：补跑一次，拿到最新配置。
watch(
  () => vaultStore.unlocked,
  (unlocked) => {
    if (unlocked) void runAutoSync();
  },
);

/** 执行一次自动检查：尊重"跳过此版本"（被跳过的版本不再提示），失败静默。 */
async function autoCheckUpdate() {
  localStorage.setItem(LAST_CHECK_KEY, todayKey());
  try {
    await updater.check(false);
    if (updater.status === "update-available" && updater.manifest) {
      notifyUpdateAvailable(updater.manifest.version);
    }
  } catch (e) {
    // 自动检查失败不打扰用户（网络不可达等），明天 12 点再试。
    console.warn("定时检查更新失败:", e);
  }
}

let noonCheckTimer: number | null = null;

/** 调度到下一个 12:00（今天未到则为今天，已过则为明天）。 */
function scheduleNextNoonCheck() {
  const now = new Date();
  const next = new Date(now);
  next.setHours(12, 0, 0, 0);
  if (next.getTime() <= now.getTime()) next.setDate(next.getDate() + 1);
  noonCheckTimer = window.setTimeout(async () => {
    await autoCheckUpdate();
    scheduleNextNoonCheck();
  }, next.getTime() - now.getTime());
}

/**
 * 退出前刷盘，最多等 1.5 秒。
 *
 * 必须有界：写盘走 IPC，若后端异常，直接 await 会让"点关闭后窗口一直不关"。
 * 超时放弃即可（丢最后 800ms 的变更，远好于关不掉窗口）。
 */
async function flushAiBeforeExit() {
  await Promise.race([
    flushAllAiPersist(),
    new Promise<void>((r) => setTimeout(r, 1500)),
  ]);
}

// 兜底：窗口被其它方式关闭（系统关机、崩溃前的卸载）时也冲刷 AI 对话写盘。
// 正常关闭路径（onCloseRequested → destroy）已在 destroy 前显式 flush。
const onPageHide = () => {
  void flushAllAiPersist();
};
window.addEventListener("pagehide", onPageHide);

onBeforeUnmount(() => {
  if (noonCheckTimer !== null) window.clearTimeout(noonCheckTimer);
  if (autoSyncTimer !== null) window.clearInterval(autoSyncTimer);
  window.removeEventListener("pagehide", onPageHide);
  unlistenClose?.();
  unlistenTrayQuit?.();
  for (const un of unlistensSync.splice(0)) un();
});
</script>

<template>
  <!-- 自绘标题栏（系统装饰已关闭），所有路由共用 -->
  <TitleBar @about="aboutVisible = true" />
  <div class="app-body">
    <router-view />
  </div>
  <!-- 关于对话框（标题栏关于按钮 / 12 点更新通知打开） -->
  <AboutDialog v-model:visible="aboutVisible" />
  <!-- SSH 二次认证挑战弹窗（全局监听，任何连接流程触发） -->
  <SshAuthPrompt />
  <!-- SSH 主机公钥变更确认弹窗（全局监听，known_hosts 冲突时触发） -->
  <HostKeyPrompt />
  <!-- SSH 认证失败手动重试弹窗（终端连接失败时收集密码/口令码重试） -->
  <SshManualAuthDialog />
</template>

<style scoped lang="scss">
/* 标题栏之下的页面容器：占满剩余高度（#app 为纵向 flex，见 main.css） */
.app-body {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
}
</style>
