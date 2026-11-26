import { defineStore } from "pinia";
import { ref, watch } from "vue";
import * as configApi from "@/api/config";
import { aiScanLocalSkills } from "@/api/ai";
import {
  defaultAppShortcuts,
  defaultAuditSettings,
  PROVIDER_DEFAULTS,
  type AppShortcutAction,
  type AuditSettings,
  type ConfigSyncSettings,
  type AppShortcuts,
  type FileAccessSettings,
  type LocalSkillInfo,
  type Settings,
  type ShortcutCommand,
  type SkillConfig,
  type SshAgentSettings,
  type SqlAgentSettings,
  type TerminalSettings,
} from "@/api/types";
import { errorMessage } from "@/utils/error";

// 命令白名单的**唯一来源是后端**（config.rs::default_command_whitelist）。
// 这里不写副本：旧实现前端兜底 10 项、后端 53 项、设置页 54 项三处漂移，
// 且都比后端宽松（2026-11-25 审查 A2）。加载后由 settings_load 覆盖；
// 兜底为空 = 一条都不免确认（fail-safe）。
const defaultSshAgent: SshAgentSettings = {
  commandWhitelist: [],
  runMode: "manual",
  terminalVisualization: true,
};
const defaultSqlAgent: SqlAgentSettings = {
  sqlMode: "readonly",
  runMode: "manual",
  terminalVisualization: true,
};
const defaultFileAccess: FileAccessSettings = {
  enabled: false,
  workspaceDirs: {},
};
/** Git 配置同步：默认未配置（仓库地址为空）。 */
const defaultConfigSync: ConfigSyncSettings = {
  repoUrl: "",
  branch: "",
  authType: "token",
  gitName: "",
  gitEmail: "",
  deviceName: "",
  autoSyncMinutes: 0,
};

const defaultTerminal: TerminalSettings = {
  theme: "dark",
  /** 空 = 未选择，按应用明暗回退默认配色（Catppuccin）。 */
  colorScheme: "",
  fontFamily: "Consolas, 'Cascadia Code', 'Courier New', monospace",
  fontSize: 14,
  lineHeight: 1.2,
  scrollback: 10000,
  copyOnSelect: true,
  /** 右键直接粘贴（PuTTY 风格）；关闭时右键弹出上下文菜单。 */
  rightClickPaste: false,
  enableWebgl: true,
  sshIdleTimeoutMinutes: 30,
  sshKeepaliveSecs: 30,
  sshConnectTimeoutSecs: 15,
  localShell: "cmd",
  desktopClients: { vnc: "app", rdp: "system" },
  rdpVerifyCert: false,
  /** 默认下载目录（终端 sz / SFTP / 对象存储共用）：空 = 每次弹保存框选择。 */
  downloadDir: "",
  /** 终端智能补全：历史命令 + 快捷命令建议弹窗（默认关闭）。 */
  suggestHistory: false,
  /** 智能补全附带 AI 建议项（默认关闭）。 */
  suggestAi: false,
  /** 安全粘贴：多行 / 危险内容粘贴前弹确认。 */
  pasteConfirm: true,
  /** 终端输出日志落盘（对新会话生效）。 */
  outputLog: false,
  /** 终端字符编码（远端服务器 locale；默认 UTF-8 不转码，GBK 老服务器切换）。 */
  encoding: "utf-8",
};

export const useSettingsStore = defineStore("settings", () => {
  const terminal = ref<TerminalSettings>({ ...defaultTerminal });
  const aiProviders = ref<Settings["ai"]["providers"]>([]);
  const aiActive = ref<string | null>(null);
  /** SSH 智能体配置（exec_ssh）。 */
  const sshAgent = ref<SshAgentSettings>({ ...defaultSshAgent });
  /** SQL 智能体配置（exec_sql）。 */
  const sqlAgent = ref<SqlAgentSettings>({ ...defaultSqlAgent });
  /** 本地文件读写配置（read_file / write_file / list_files）。 */
  const fileAccess = ref<FileAccessSettings>({ ...defaultFileAccess, workspaceDirs: {} });
  const configSync = ref<ConfigSyncSettings>({ ...defaultConfigSync });
  /** 日志审计设置（记录哪些类型的操作、保留多久）。 */
  const audit = ref<AuditSettings>(defaultAuditSettings());
  /** 可复用 skill 列表（注入对应 domain 的 system prompt）。 */
  const skills = ref<SkillConfig[]>([]);
  /** 本地技能目录（Agent Skills 格式：`<技能>/SKILL.md`）；空串 = 未配置。 */
  const localSkillsDir = ref("");
  /** 是否把本地技能的名称 + 描述注入智能体提示词（模型据此按需加载）。 */
  const localSkillsCatalog = ref(true);
  /** 本地技能目录的扫描结果。运行期状态（不持久化）：目录变化时自动重扫。 */
  const localSkills = ref<LocalSkillInfo[]>([]);
  const localSkillsWarnings = ref<string[]>([]);
  /** 最近一次扫描的错误（目录不存在等）；空串 = 正常。 */
  const localSkillsError = ref("");
  const localSkillsScanning = ref(false);
  /** 快捷命令列表（终端底部按钮栏 + 快捷键绑定）。 */
  const shortcuts = ref<ShortcutCommand[]>([]);
  /** 快捷命令有序分组名列表。 */
  const shortcutGroups = ref<string[]>([]);
  /** 快捷命令栏展开状态（多行换行显示），持久化。 */
  const shortcutBarExpanded = ref(false);
  /** 应用级快捷键绑定（action -> 组合键）。 */
  const appShortcuts = ref<AppShortcuts>(defaultAppShortcuts());
  /** 会话侧栏宽度（px），拖拽调整后持久化。 */
  const sidebarWidth = ref(240);
  /** 会话侧栏是否收起（终端页），持久化。默认展开。 */
  const sidebarCollapsed = ref(false);
  /** 最近成功连接的会话 id（最近的在前，最多 10 个）。 */
  const recentSessionIds = ref<string[]>([]);
  /** 是否启用锁定功能（导航栏显示「锁定」按钮）。 */
  const vaultLockEnabled = ref(true);
  /** 关闭窗口时最小化到托盘（默认开启；后端按此设置创建/移除托盘图标）。 */
  const closeToTray = ref(true);
  const loaded = ref(false);

  /** 主题缓存键：index.html 内联脚本在页面加载时读取，提前恢复 dark class，
   *  消除刷新/启动时的白屏闪烁。仅持久化路径（load/setTerminal）写入——
   *  设置页"预览"只切 class 不写 store，不会污染缓存，刷新后按磁盘真实主题恢复。 */
  const THEME_CACHE_KEY = "xterm-theme";

  function syncThemeCache() {
    try {
      localStorage.setItem(THEME_CACHE_KEY, terminal.value.theme);
    } catch {
      // localStorage 不可用（隐私模式等）不影响功能。
    }
  }

  /**
   * JSON 深比较（对象键序无关）——用于"只在真的变了才赋值"，避免每次保存都
   * 换掉 `terminal` 的引用触发终端全量 refit。
   */
  function sameJson(a: unknown, b: unknown): boolean {
    if (a === b) return true;
    if (typeof a !== typeof b) return false;
    if (Array.isArray(a) || Array.isArray(b)) {
      if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) return false;
      return a.every((v, i) => sameJson(v, b[i]));
    }
    if (a && b && typeof a === "object") {
      const ao = a as Record<string, unknown>;
      const bo = b as Record<string, unknown>;
      const ka = Object.keys(ao);
      const kb = Object.keys(bo);
      if (ka.length !== kb.length) return false;
      return ka.every((k) => sameJson(ao[k], bo[k]));
    }
    return false;
  }

  /**
   * 把后端返回的设置写进 store（`load` 与 `save` 后的合并结果共用）。
   *
   * 每段都先比较再赋值：`save()` 之后会把后端**合并结果**回灌进来（多开时可能
   * 含另一实例的修改），值没变就不动，避免无谓的响应式更新与终端 refit。
   */
  function applySettings(s: Settings) {
    const nextTerminal: TerminalSettings = { ...defaultTerminal, ...s.terminal };
    // desktopClients 是嵌套对象：浅展开不会补默认值，这里显式嵌套合并，
    // 兼容旧配置文件缺该键或只缺其中某个字段的情况。
    nextTerminal.desktopClients = {
      ...defaultTerminal.desktopClients,
      ...(s.terminal.desktopClients ?? {}),
    };
    if (!sameJson(nextTerminal, terminal.value)) {
      terminal.value = nextTerminal;
    }
    // 主题缓存无条件同步：index.html 的启动脚本靠它提前设好 dark class，
    // 缓存与磁盘不一致会在冷启动时闪一下错误主题（写一个小键值，成本可忽略）。
    syncThemeCache();
    // 旧配置缺模型参数字段时补默认值（后端 serde default 已兜底，这里防御旧前端缓存）。
    const nextProviders = (s.ai.providers ?? []).map((p) => ({
      ...PROVIDER_DEFAULTS,
      ...p,
    }));
    if (!sameJson(nextProviders, aiProviders.value)) aiProviders.value = nextProviders;
    // `?? null`：后端理论上恒返回 null，但旧缓存/异常载荷给 undefined 时
    // 归一成 null，避免 `string | null` 的 ref 里混进 undefined。
    if ((s.ai.active ?? null) !== aiActive.value) aiActive.value = s.ai.active ?? null;
    // sshAgent：优先用新字段；缺失时从旧字段迁移（后端已迁移一次，这里兼容旧前端缓存）。
    const nextSshAgent: SshAgentSettings = s.ai.sshAgent
      ? { ...defaultSshAgent, ...s.ai.sshAgent }
      : {
          commandWhitelist: s.ai.commandWhitelist ?? defaultSshAgent.commandWhitelist,
          // 旧"白名单自动放行"开关 → 白名单运行模式。
          runMode: s.ai.autoApproveWhitelist ? "whitelist" : defaultSshAgent.runMode,
          terminalVisualization:
            s.ai.terminalVisualization ?? defaultSshAgent.terminalVisualization,
        };
    if (!sameJson(nextSshAgent, sshAgent.value)) sshAgent.value = nextSshAgent;
    const nextSqlAgent: SqlAgentSettings = { ...defaultSqlAgent, ...(s.ai.sqlAgent ?? {}) };
    if (!sameJson(nextSqlAgent, sqlAgent.value)) sqlAgent.value = nextSqlAgent;
    const nextFileAccess: FileAccessSettings = {
      enabled: s.ai.fileAccess?.enabled ?? false,
      workspaceDirs: { ...(s.ai.fileAccess?.workspaceDirs ?? {}) },
    };
    if (!sameJson(nextFileAccess, fileAccess.value)) fileAccess.value = nextFileAccess;
    const nextSkills = s.ai.skills ?? [];
    if (!sameJson(nextSkills, skills.value)) skills.value = nextSkills;
    const nextLocalDir = s.ai.localSkillsDir ?? "";
    if (nextLocalDir !== localSkillsDir.value) localSkillsDir.value = nextLocalDir;
    const nextLocalCatalog = s.ai.localSkillsCatalog ?? true;
    if (nextLocalCatalog !== localSkillsCatalog.value) {
      localSkillsCatalog.value = nextLocalCatalog;
    }
    const nextCommands = s.shortcuts?.commands ?? [];
    if (!sameJson(nextCommands, shortcuts.value)) shortcuts.value = nextCommands;
    const nextGroups = s.shortcuts?.groups ?? [];
    if (!sameJson(nextGroups, shortcutGroups.value)) shortcutGroups.value = nextGroups;
    const nextExpanded = s.shortcuts?.expanded ?? false;
    if (nextExpanded !== shortcutBarExpanded.value) shortcutBarExpanded.value = nextExpanded;
    const nextAppShortcuts = { ...defaultAppShortcuts(), ...(s.shortcuts?.app ?? {}) };
    if (!sameJson(nextAppShortcuts, appShortcuts.value)) appShortcuts.value = nextAppShortcuts;
    // 旧配置文件没有这些字段（或后端默认 0）时回退默认值。
    const nextSidebarWidth =
      typeof s.sidebarWidth === "number" && s.sidebarWidth >= 120 ? s.sidebarWidth : 240;
    if (nextSidebarWidth !== sidebarWidth.value) sidebarWidth.value = nextSidebarWidth;
    const nextCollapsed = s.sidebarCollapsed ?? false;
    if (nextCollapsed !== sidebarCollapsed.value) sidebarCollapsed.value = nextCollapsed;
    const nextRecent = s.recentSessionIds ?? [];
    if (!sameJson(nextRecent, recentSessionIds.value)) recentSessionIds.value = nextRecent;
    // 兼容旧配置文件无该字段（默认开启锁定功能）。
    const nextVaultLock = s.vaultLockEnabled ?? true;
    if (nextVaultLock !== vaultLockEnabled.value) vaultLockEnabled.value = nextVaultLock;
    // 兼容旧配置文件无该字段（默认关闭到托盘）。
    const nextCloseToTray = s.closeToTray ?? true;
    if (nextCloseToTray !== closeToTray.value) closeToTray.value = nextCloseToTray;
    // 旧配置文件没有 configSync 段：补默认值。
    const nextConfigSync: ConfigSyncSettings = { ...defaultConfigSync, ...(s.configSync ?? {}) };
    if (!sameJson(nextConfigSync, configSync.value)) configSync.value = nextConfigSync;
    // 旧配置文件没有 audit 段：补默认值（默认全部记录、保留 180 天）。
    const nextAudit: AuditSettings = { ...defaultAuditSettings(), ...(s.audit ?? {}) };
    if (!sameJson(nextAudit, audit.value)) audit.value = nextAudit;
  }

  async function load() {
    const s = await configApi.settingsLoad();
    applySettings(s);
    loaded.value = true;
  }

  async function save() {
    const s: Settings = {
      terminal: terminal.value,
      ai: {
        providers: aiProviders.value,
        active: aiActive.value,
        sshAgent: sshAgent.value,
        sqlAgent: sqlAgent.value,
        fileAccess: fileAccess.value,
        skills: skills.value,
        localSkillsDir: localSkillsDir.value,
        localSkillsCatalog: localSkillsCatalog.value,
      },
      shortcuts: {
        commands: shortcuts.value,
        groups: shortcutGroups.value,
        app: appShortcuts.value,
        expanded: shortcutBarExpanded.value,
      },
      firstRun: false,
      sidebarWidth: sidebarWidth.value,
      sidebarCollapsed: sidebarCollapsed.value,
      recentSessionIds: recentSessionIds.value,
      vaultLockEnabled: vaultLockEnabled.value,
      closeToTray: closeToTray.value,
      configSync: configSync.value,
      audit: audit.value,
    };
    // 后端返回**合并结果**（多开时可能含另一实例的修改）：回灌到 store，
    // 使前端与后端基线一致——否则"改回原值"会被误判成"没改过"而被磁盘上的
    // 中间值覆盖（2026-11-25 自检修复）。
    const merged = await configApi.settingsSave(s);
    applySettings(merged);
    // 技能目录刚改过、而此前那次扫描读到的还是旧设置（见 scanLocalSkills）时补扫一次。
    if (localSkillsDir.value.trim() !== scannedDir) void scanLocalSkills();
  }

  /** 读取某个应用快捷键的当前绑定（无则返回默认）。 */
  function getAppShortcut(action: AppShortcutAction): string {
    return appShortcuts.value[action] ?? "";
  }

  /** 设置某个应用快捷键绑定（传空串清除绑定）。 */
  function setAppShortcut(action: AppShortcutAction, combo: string) {
    appShortcuts.value = { ...appShortcuts.value, [action]: combo };
  }

  /** 重置全部应用快捷键为默认。 */
  function resetAppShortcuts() {
    appShortcuts.value = defaultAppShortcuts();
  }

  function setTerminal(patch: Partial<TerminalSettings>) {
    terminal.value = { ...terminal.value, ...patch };
    syncThemeCache();
  }

  /** 设置会话侧栏宽度（调用方负责 save() 持久化）。 */
  function setSidebarWidth(w: number) {
    sidebarWidth.value = Math.round(w);
  }

  /** 切换会话侧栏展开/收起（调用方负责 save() 持久化）。 */
  function toggleSidebar() {
    sidebarCollapsed.value = !sidebarCollapsed.value;
  }

  /** 记录一次成功连接：去重置顶，最多保留 10 个（调用方负责 save() 持久化）。 */
  function recordRecentSession(id: string) {
    recentSessionIds.value = [id, ...recentSessionIds.value.filter((x) => x !== id)].slice(0, 10);
  }

  /** 新增一条快捷命令（返回新 id）。 */
  function addShortcut(group?: string): string {
    const id = `sc-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
    shortcuts.value.push({ id, label: "新命令", command: "", shortcut: null, group: group ?? null });
    return id;
  }

  /** 更新快捷命令（按 id）。 */
  function updateShortcut(id: string, patch: Partial<ShortcutCommand>) {
    const s = shortcuts.value.find((x) => x.id === id);
    if (s) Object.assign(s, patch);
  }

  /** 删除快捷命令。 */
  function removeShortcut(id: string) {
    shortcuts.value = shortcuts.value.filter((x) => x.id !== id);
  }

  // --- 快捷命令分组管理 ---------------------------------------------------

  /** 添加分组（若已存在则忽略）。 */
  function addShortcutGroup(name: string) {
    const trimmed = name.trim();
    if (trimmed && !shortcutGroups.value.includes(trimmed)) {
      shortcutGroups.value.push(trimmed);
    }
  }

  /** 删除分组（同时清除该组下命令的 group 字段）。 */
  function removeShortcutGroup(name: string) {
    shortcutGroups.value = shortcutGroups.value.filter((g) => g !== name);
    shortcuts.value.forEach((sc) => {
      if (sc.group === name) sc.group = null;
    });
  }

  /** 重命名分组。 */
  function renameShortcutGroup(oldName: string, newName: string) {
    const idx = shortcutGroups.value.indexOf(oldName);
    if (idx !== -1) shortcutGroups.value[idx] = newName;
    shortcuts.value.forEach((sc) => {
      if (sc.group === oldName) sc.group = newName;
    });
  }

  // --- skill CRUD ---

  /** 新增一条 skill（返回新 id）。 */
  function addSkill(skill: Omit<SkillConfig, "id">): string {
    const id = `skill-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
    skills.value.push({ ...skill, id });
    return id;
  }

  /** 更新一条 skill。 */
  function updateSkill(id: string, patch: Partial<SkillConfig>) {
    const idx = skills.value.findIndex((s) => s.id === id);
    if (idx !== -1) skills.value[idx] = { ...skills.value[idx], ...patch };
  }

  /** 删除一条 skill。 */
  function removeSkill(id: string) {
    skills.value = skills.value.filter((s) => s.id !== id);
  }

  /** 切换一条 skill 的启用状态。 */
  function toggleSkill(id: string) {
    const s = skills.value.find((x) => x.id === id);
    if (s) s.enabled = !s.enabled;
  }

  // --- 本地技能目录 ---

  /** 最近一次完成扫描时对应的目录（空串 = 未配置）。save 之后据此判断要不要补扫。 */
  let scannedDir = "";
  /** 扫描序号：目录连续变化时只采纳最后一次扫描的结果。 */
  let scanSeq = 0;

  /** 扫描本地技能目录（设置页展示 + AI 面板的技能目录）。
   *
   * 后端按**已保存**的设置读目录：目录刚改、还没保存完的那次扫描可能读到旧目录
   * （返回的 dir 与当前不符），结果直接丢弃，由 save() 末尾的补扫兜底。 */
  async function scanLocalSkills() {
    const seq = ++scanSeq;
    const dir = localSkillsDir.value.trim();
    if (!dir) {
      scannedDir = "";
      localSkills.value = [];
      localSkillsWarnings.value = [];
      localSkillsError.value = "";
      return;
    }
    localSkillsScanning.value = true;
    try {
      const res = await aiScanLocalSkills();
      if (seq !== scanSeq || res.dir !== dir) return;
      scannedDir = dir;
      localSkills.value = res.skills;
      localSkillsWarnings.value = res.warnings;
      localSkillsError.value = "";
    } catch (e) {
      if (seq !== scanSeq) return;
      scannedDir = dir;
      localSkills.value = [];
      localSkillsWarnings.value = [];
      localSkillsError.value = errorMessage(e);
    } finally {
      if (seq === scanSeq) localSkillsScanning.value = false;
    }
  }

  // 设置加载完成、或技能目录变了（本窗口改 / 别的窗口保存后重载）：重新扫描。
  watch([loaded, localSkillsDir], ([isLoaded]) => {
    if (isLoaded) void scanLocalSkills();
  });

  return {
    terminal,
    aiProviders,
    aiActive,
    sshAgent,
    sqlAgent,
    fileAccess,
    skills,
    localSkillsDir,
    localSkillsCatalog,
    localSkills,
    localSkillsWarnings,
    localSkillsError,
    localSkillsScanning,
    scanLocalSkills,
    shortcuts,
    shortcutGroups,
    shortcutBarExpanded,
    appShortcuts,
    sidebarWidth,
    sidebarCollapsed,
    recentSessionIds,
    vaultLockEnabled,
    closeToTray,
    configSync,
    audit,
    loaded,
    load,
    save,
    setTerminal,
    setSidebarWidth,
    toggleSidebar,
    recordRecentSession,
    addShortcut,
    updateShortcut,
    removeShortcut,
    addShortcutGroup,
    removeShortcutGroup,
    renameShortcutGroup,
    getAppShortcut,
    setAppShortcut,
    resetAppShortcuts,
    addSkill,
    updateSkill,
    removeSkill,
    toggleSkill,
  };
});
