<!--
  McpInstancePanel.vue — 单个 MCP 实例（SSH / DB / File）的配置与管理面板。

  作为 McpView 的三个 Tab 共用组件，按 kind 区分：
  - kind="ssh"：对外暴露 exec_ssh + 文件工具，绑定一个 SSH 会话。
  - kind="db"：对外暴露 exec_sql，绑定一个 DB profile。
  - kind="file"：对外暴露 list_files/upload_file/download_file，绑定一个文件账号（S3 / FTP / FTPS / SMB / NFS，仅 bound 模式）。

  资源模式（resourceMode）：
  - "bound"（默认）：绑定资源为 SSH 会话 / DB profile / 文件账号，工具只传 command/sql/path 等。
  - "client"（客户端直连）：免绑定实例，调用方在工具参数中传
    host/port/username/password，凭据即用即弃、不存储不落日志。
    （File MCP 不支持 client 模式）
  - "multi"（多机 / 多会话模式，SSH 与 DB）：勾选一组资源（SSH 会话 / 数据库连接）
    授权给外部 AI，工具调用必传 target（授权目标的展示名，重名自动加 #序号 后缀），
    由 AI 自行决定每次执行的目标；越权 target 被拒绝。DB 另暴露只读 list_databases
    供 AI 路由（跨库联查、把数据从一个库处理到另一个库）。运行中调整勾选可热切换即时生效。

  功能：
  - 资源模式开关（直连模式隐藏绑定 UI 并展示安全提示；File kind 隐藏此开关）。
  - 连接保持（仅 SSH 的会话配置 / 多机 / 堡垒机模式）：已认证的连接空闲多久后
    断开，保存即生效；0 = 不保持。
  - 绑定资源下拉（启动前/后均可改；运行中改后提示"需重启生效"，
    multi 模式的勾选集合变更可热切换）。
  - 监听地址（默认 127.0.0.1；可改为 0.0.0.0 / 局域网 IP 对外开放）与端口可编辑。
  - token 生成 / 复制。
  - 启停按钮 + 运行状态徽标 + SSE 端点。
  - 客户端配置 JSON（一键复制）。
  - 对外监听（0.0.0.0）风险提示。
-->
<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import { ElMessage } from "element-plus";
import HelpTip from "@/components/HelpTip.vue";
import StatusDot from "@/components/StatusDot.vue";
import { useMcpStore } from "@/stores/mcp";
import { useSessionsStore } from "@/stores/sessions";
import { useTerminalsStore } from "@/stores/terminals";
import { useSettingsStore } from "@/stores/settings";
import { dbListProfiles, dbConnect, dbListDatabases, dbDisconnect } from "@/api/db";
import { fileAccountLabel, fileAccountList } from "@/api/fileBackend";
import type { FileAccount } from "@/api/fileBackend";
import type { McpBoundSource, McpInstanceConfig, McpKind } from "@/api/mcp";
import type { DbProfile, Session } from "@/api/types";
import { normalizeKind } from "@/stores/db";

const props = defineProps<{ kind: McpKind }>();

const mcp = useMcpStore();
const sessions = useSessionsStore();
const terminalsStore = useTerminalsStore();

/** 该 kind 的可用资源列表（ssh→SSH 会话；db→DB profile；file→文件账号）。 */
const sshSessions = ref<Session[]>([]);
const dbProfiles = ref<DbProfile[]>([]);
const fileAccounts = ref<FileAccount[]>([]);

/** DB MCP 专用：绑定 profile 后可选的数据库列表。 */
const databases = ref<string[]>([]);
const loadingDbs = ref(false);

const isSsh = computed(() => props.kind === "ssh");
const isFile = computed(() => props.kind === "file");
const isDb = computed(() => props.kind === "db");
/** kind 中文标题。 */
const title = computed(() => (isSsh.value ? "SSH MCP" : isFile.value ? "File MCP" : "DB MCP"));
/** 该 kind 对外暴露的工具说明（按资源模式/绑定来源分支）。 */
const toolHint = computed(() => {
  if (isFile.value) {
    return "对外暴露 list_files(path) / upload_file(localPath, remotePath) / download_file(remotePath, localPath)，\
目标即下方绑定的文件账号（S3 / FTP / FTPS / SMB / NFS）。File MCP 仅支持绑定模式。";
  }
  if (clientMode.value) {
    return isSsh.value
      ? "对外暴露 exec_ssh(host/port/username/password/command)：目标服务器由调用方在参数中指定，免绑定本地实例。"
      : "对外暴露 exec_sql(host/port/username/password/database/sql)，以及 export_sql / source_sql\
（把表或查询结果导出为本地 SQL 文件 / 执行本地 SQL 文件，默认需人工确认，「完全访问」运行模式除外）：\
目标数据库由调用方在参数中指定，免绑定本地实例。";
  }
  if (bastionMode.value) {
    return "对外暴露 bastion_list_hosts（只读，列资产菜单）/ bastion_create_session(host)（进入目标主机，返回 sessionId）\
/ bastion_session_exec(sessionId, command) / bastion_upload_file(sessionId, localPath, remotePath)（经会话 shell 上传本地文件到目标主机）\
/ bastion_download_file(sessionId, remotePath, localPath)（经会话 shell 把目标主机上的文件下载到本地）\
/ bastion_close_session / bastion_list_sessions（只读）。\
AI 经下方绑定的堡垒机（SSH 会话配置）按需进出资产主机：所有主机会话复用同一条已认证连接，\
动态口令/MFA 仅在首次建立连接时输入一次；若配置了登录后命令会先执行它。会话空闲自动回收。";
  }
  if (multiMode.value) {
    return isSsh.value
      ? "对外暴露 exec_ssh(target, command) / list_files / upload_file / download_file（均需 target）\
与只读 list_machines()（机器清单）。target 由外部 AI 从下方勾选的机器中自行选择，\
越权 target 会被拒绝并回显可用清单。"
      : "对外暴露 exec_sql(target, sql[, database])、export_sql / source_sql（把表或查询结果导出为本地 SQL 文件 /\
执行本地 SQL 文件，默认需人工确认，「完全访问」运行模式除外）与只读 list_databases()（连接清单）。\
target 由外部 AI 从下方勾选的连接中自行选择，越权 target 会被拒绝并回显可用清单。\
跨库联查 / 搬运数据时由 AI 分别对各个 target 调用（单次调用只落在一个连接上）；\
数据量大时用 export_sql 从源库导出、再用 source_sql 导入目标库。";
  }
  if (terminalBound.value) {
    return "对外暴露 exec_ssh(command)：命令写入下方绑定的终端标签页执行（支持 A→B→C 跳板嵌套，\
命令在终端当前所在的远端主机上执行，用户可实时看到执行过程）。\
upload_file / download_file：经 ZMODEM（rz / sz）在该终端当前所在的主机上传下载文件，\
要求该主机安装 lrzsz；传输期间终端标签页须保持打开。";
  }
  return isSsh.value
    ? "对外暴露 exec_ssh(command)，目标服务器即下方绑定的 SSH 会话。"
    : "对外暴露 exec_sql(sql) 与 export_sql / source_sql（把表或查询结果导出为本地 SQL 文件 / 执行本地 SQL 文件，\
默认需人工确认，「完全访问」运行模式除外），目标数据库即下方绑定的连接。";
});

const config = computed(() => {
  if (isSsh.value) return mcp.sshConfig;
  if (isFile.value) return mcp.fileConfig;
  return mcp.dbConfig;
});
const status = computed(() => {
  if (isSsh.value) return mcp.sshStatus;
  if (isFile.value) return mcp.fileStatus;
  return mcp.dbStatus;
});
const loading = computed(() => mcp.loading[props.kind]);

/** 客户端直连模式（免绑定实例）：目标与账密由调用方在工具参数中传入。File 不支持。 */
const clientMode = computed(() => !isFile.value && config.value.resourceMode === "client");

/**
 * 多机 / 多会话模式（SSH 与 DB）：勾选一组资源（机器 / 数据库连接）授权给外部 AI，
 * 由 AI 按工具参数 target 自选目标。File 不支持。
 */
const multiMode = computed(() => !isFile.value && config.value.resourceMode === "multi");

/** 多机 / 多会话模式的叫法与勾选对象（界面文案）：SSH 是「多机模式 · 机器」，DB 是「多会话模式 · 数据库连接」。 */
const multiModeLabel = computed(() => (isSsh.value ? "多机模式" : "多会话模式"));
const multiTargetNoun = computed(() => (isSsh.value ? "机器" : "数据库连接"));
const multiTargetUnit = computed(() => (isSsh.value ? "一台机器" : "一个数据库连接"));

/** 多会话模式可勾选的连接：MCP 的 exec_sql 只支持 MySQL / PostgreSQL，SQLite 连接不列出。 */
const mcpDbProfiles = computed(() =>
  dbProfiles.value.filter((p) => normalizeKind(p.kind) !== "sqlite"),
);

/** 多会话模式多选项的展示名：连接名 + 地址 + 默认库（供用户辨认该勾哪个）。 */
function dbProfileLabel(p: DbProfile): string {
  return `${p.name} (${p.host}:${p.port}${p.defaultDatabase ? "/" + p.defaultDatabase : ""})`;
}

/** 堡垒机模式（仅 SSH）：绑定堡垒机 SSH 会话配置，以「会话」为单位按需进出资产主机。 */
const bastionMode = computed(() => isSsh.value && config.value.resourceMode === "bastion");

/** 多机模式的勾选集合（旧配置无 resourceIds 字段时兜底为空数组，避免 multiple select 收到 undefined）。 */
const selectedIds = computed<string[]>({
  get: () => config.value.resourceIds ?? [],
  set: (v) => {
    config.value.resourceIds = v;
  },
});

/** 多会话（DB）标记为只读保护的连接 id 集合。 */
const readOnlyIdSet = computed(() => new Set(config.value.readOnlyResourceIds ?? []));

/** 多会话（DB）已勾选连接清单（含去重展示名、地址与只读状态，供逐项开关只读保护）。 */
const selectedDbItems = computed(() => {
  if (!multiMode.value || !isDb.value) return [];
  const ids = selectedIds.value;
  if (!ids.length) return [];
  const selected = ids
    .map((id) => dbProfiles.value.find((p) => p.id === id))
    .filter((p): p is DbProfile => !!p);
  const names = displayNamesOf(selected);
  return ids.map((id) => {
    const p = dbProfiles.value.find((x) => x.id === id);
    return {
      id,
      displayName: names.get(id) ?? "(连接已删除)",
      meta: p ? `${p.kind} · ${p.host}:${p.port}${p.defaultDatabase ? "/" + p.defaultDatabase : ""}` : "",
      readOnly: readOnlyIdSet.value.has(id),
    };
  });
});

/** 绑定来源（兼容旧配置无该字段的情况）。 */
const boundSource = computed<McpBoundSource>(
  () => config.value.boundSource ?? "config",
);

/**
 * 模式 / 绑定方式（下拉框展示用）：
 * - "config"：会话配置绑定（bound + boundSource=config）
 * - "terminal"：终端标签页绑定（bound + boundSource=terminal）
 * - "multi"：多机 / 多会话模式（resourceMode=multi，SSH / DB：勾选一组机器 / 数据库
 *   连接，AI 按 target 自选）
 * - "bastion"：堡垒机模式（resourceMode=bastion，仅 SSH：绑定堡垒机会话配置，
 *   以「会话」为单位按需进出资产主机）
 * - "client"：客户端直连（resourceMode=client，免绑定）
 */
const mode = computed<"config" | "terminal" | "multi" | "bastion" | "client">(() => {
  if (config.value.resourceMode === "client") return "client";
  if (config.value.resourceMode === "multi") return "multi";
  if (config.value.resourceMode === "bastion") return "bastion";
  return boundSource.value === "terminal" ? "terminal" : "config";
});

/** 终端标签页绑定模式（SSH kind + bound 模式 + 来源为 terminal）。 */
const terminalBound = computed(
  () => isSsh.value && !clientMode.value && !multiMode.value && !bastionMode.value && boundSource.value === "terminal",
);

/** 「连接保持」适用的模式（仅 SSH）：会话配置 / 多机（exec 连接缓存）与堡垒机（基础连接）。 */
const connKeepVisible = computed(
  () =>
    isSsh.value &&
    (mode.value === "config" || multiMode.value || bastionMode.value),
);

/** 「连接保持」的说明（悬浮帮助）：含义随模式不同。 */
const connKeepHint = computed(() =>
  bastionMode.value
    ? "堡垒机的 SSH 连接会完成一次认证（含动态口令/MFA），之后所有目标主机复用这条连接开新通道，不再要求验证码。这里配置它空闲多久后断开：期间的新请求都免 MFA；0 = 不保持（最后一个会话关闭即断开，下次需要重新验证）。保存即生效。"
    : "exec_ssh 会复用已认证的连接：首次调用时连接并认证（启用动态口令/MFA 的服务器此时会弹一次验证码窗口），之后的调用直接复用，每条命令各开一个独立通道、不保留 cd / 环境变量等 shell 状态。这里配置连接空闲多久后断开；0 = 不保持（每条命令执行完就断开，下次重新握手认证——连续调用时较慢，启用 MFA 的服务器每次都要输验证码）。保存即生效。",
);

/** 模式 / 绑定方式的说明（悬浮帮助）。 */
const modeHint = computed(() => {
  if (bastionMode.value) {
    return "以「会话」为单位按需进出堡垒机资产主机：AI 先用 bastion_list_hosts 查看资产菜单，\
bastion_create_session 进入目标主机拿到 sessionId，bastion_session_exec 在该主机执行命令，\
bastion_close_session 关闭。\n\
连接模型：首次请求会与堡垒机建立一条连接（若账号启用动态口令/MFA，此时会弹全局验证码窗口，\
120 秒内输入即可），之后所有目标主机都在这条已认证连接上开新通道复用，不再要求验证码；\
连接空闲超过「连接保持」时长、或服务停止时才断开。\n\
若配置了「登录后命令」（如 sudo su -），AI 进入主机后会先执行它，随后的命令都在该上下文执行。\n\
会话空闲超过「会话空闲回收」时长会自动断开；切换到/离开本模式需重启服务。";
  }
  if (multiMode.value) {
    if (isDb.value) {
      return "勾选一组数据库连接授权给外部 AI：每次 exec_sql 由 AI 按连接名 / 地址 / 默认库 / 分组\
自行决定目标（参数 target），另有只读 list_databases 列出连接清单。\
适合跨库联查，或把数据从一个库处理到另一个库——AI 先在源库查询，再对目标库执行写入。\
重名连接的目标名自动加 #序号 后缀；确认卡片与日志都会显示目标连接。\
授权的是连接：AI 可在该连接账号有权限的库上执行 SQL（可用 database 参数指定库）。\
运行中调整勾选即时生效；切换到/离开本模式需重启服务。";
    }
    return "勾选一组机器授权给外部 AI：每次工具调用由 AI 按机器名 / 地址 / 标签自行决定目标\
（参数 target）。重名机器的目标名自动加 #序号 后缀；确认卡片与日志都会显示目标机器。\
exec_ssh 按机器复用已认证的连接（空闲超过「连接保持」时长后断开），从勾选里移出某台机器时它的连接立即断开。\
运行中调整勾选即时生效；切换到/离开本模式需重启服务。";
  }
  if (terminalBound.value) {
    return "命令将写入所选终端执行：终端当前在哪个远端主机（含 A→B→C 跳板嵌套）\
命令就在哪个主机上执行。执行期间请勿手动操作该终端；终端关闭后绑定失效，需重新选择。";
  }
  if (clientMode.value) {
    return "调用方在工具参数中传 host/port/username/password，凭据仅本次调用有效，\
不存储不落日志。适用于调用方自带账密表的巡检场景。";
  }
  return "命令在 X-Term 自己建立的连接上执行，不打扰终端：首次调用时连接并认证，之后的调用\
复用这条已认证连接，每条命令各开一个独立通道、不保留 cd / 环境变量等 shell 状态；\
启用动态口令 / MFA 的服务器只在首次连接时验证一次。连接空闲超过「连接保持」时长后断开，\
设为 0 则每次调用都新建连接。\
只能到达本机直接连到的服务器，无法执行到跳板后的主机（如 A→B→C 中的 C）。需要时切换为「终端标签页」。";
});

/** 多机勾选控件的悬浮帮助。 */
const machinesHint =
  "目标名即会话名（重名自动加 #序号 后缀），会连同地址与标签暴露给外部 AI 做路由决策。\
AI 只能在勾选的机器里选择目标，越权 target 会被拒绝。";

/** 多会话模式勾选控件的悬浮帮助。 */
const databasesHint =
  "目标名即连接名（重名自动加 #序号 后缀），会连同类型 / 地址 / 用户 / 默认库 / 分组暴露给外部 AI 做路由决策。\
AI 只能在勾选的连接里选择目标，越权 target 会被拒绝；SQLite 连接不被 MCP 支持，不在列表里。";

/** 运行模式选项（与 AI 助手的执行模式语义一致）。 */
const RUN_MODE_OPTIONS: {
  value: "manual" | "whitelist" | "auto" | "full";
  label: string;
  desc: string;
}[] = [
  {
    value: "manual",
    label: "手动运行",
    desc: "所有调用都弹出确认，批准后才执行",
  },
  {
    value: "whitelist",
    label: "白名单运行",
    desc: "白名单内自动放行，其余弹出确认",
  },
  {
    value: "auto",
    label: "自动运行",
    desc: "全部自动执行（文件传输仍需确认）",
  },
  {
    value: "full",
    label: "完全访问",
    desc: "全部自动执行，文件传输与 SQL 文件导入导出也不弹确认",
  },
];

/** 下拉选项说明：白名单模式的具体含义随资源类型变化。 */
const runModeOptions = computed(() =>
  RUN_MODE_OPTIONS.map((opt) =>
    opt.value === "whitelist"
      ? {
          ...opt,
          desc: isSsh.value
            ? "命令白名单内自动执行，其余弹确认"
            : isFile.value
              ? "读操作自动执行，上传/下载弹确认"
              : "只读 SQL 自动执行，其余弹确认",
        }
      : opt,
  ),
);

/** 运行模式的说明（悬浮帮助）。 */
const runModeHint =
  "与 AI 助手的执行模式语义一致：手动运行 = 所有调用人工确认；\
白名单运行 = 白名单内自动放行（SSH 为「设置 → AI」的命令白名单、DB 为只读 SQL、\
文件为读操作），其余人工确认；自动运行 = 全部自动执行，但文件传输（upload_file / \
download_file 等）与 DB 的 export_sql / source_sql 仍强制人工确认；\
完全访问 = 连文件传输与 SQL 文件工具也不弹确认，外部 AI 可直接读写本机任意路径\
（下载仍禁止写入 X-Term 数据目录），仅在完全可信的环境使用。\
DB 多会话模式的「只读保护」不受运行模式影响，仍在后端硬拦截。";

/** 记录执行日志开关的说明（悬浮帮助）。 */
const logHint =
  "每次调用的时间、命令与结果写入本地日志文件（位于应用数据目录 mcp-logs/，含 SQL 与耗时）。\
开启后每次启动服务生成一个日志文件，重启服务后生效。";

/** 「暴露本地技能」用的技能库状态：技能目录在「设置 › AI › 技能」配置，所有 MCP 实例共用。 */
const settings = useSettingsStore();
const skillsState = computed(() => {
  if (!settings.localSkillsDir) return "尚未配置技能目录（配置后本服务自动带上技能）";
  if (settings.localSkillsError) return "技能目录不可用";
  return `当前技能库共 ${settings.localSkills.length} 个技能`;
});
const skillsHint = computed(
  () =>
    "把「设置 › AI › 技能」里配置的本地技能库（Agent Skills 格式，与内置 AI 助手共用）开放给连接本服务的外部 MCP 客户端：\
list_skills / load_skill 两个只读工具（模型自主按需加载，含技能的附带文件）、技能资源（xterm://skill/<技能名>）、\
以及每条技能一个提示词（支持提示词的客户端里显示为斜杠命令）。\
读取受技能目录沙箱约束、无需人工确认，照常进执行日志与审计；监听在对外地址时，持 token 的客户端都能读到技能目录里的文本文件。\
保存后即时生效（客户端需重新拉取工具列表）。" + skillsState.value + "。",
);

/** 已打开的终端标签页（含断开的，断开的禁选；连接中的无 instanceId 不列出）。 */
const terminalOptions = computed(() =>
  terminalsStore.tabs
    .filter((t) => t.instanceId)
    .map((t) => ({
      instanceId: t.instanceId,
      session: t.session,
      // 与 TabBar 一致的显示标题（尊重页签重命名）。
      displayTitle: t.displayTitle,
      disconnected: t.disconnected,
      connecting: t.connecting,
    })),
);

/** 该 kind 是否有可用资源可选。 */
const hasResources = computed(() => {
  if (isSsh.value) {
    // 终端绑定模式：有已打开的终端即可；否则看会话配置。
    return terminalBound.value
      ? terminalOptions.value.some((t) => t.instanceId && !t.disconnected)
      : sshSessions.value.length > 0;
  }
  if (isFile.value) return fileAccounts.value.length > 0;
  // 多会话模式只能勾 MySQL / PostgreSQL 连接。
  return (multiMode.value ? mcpDbProfiles.value : dbProfiles.value).length > 0;
});

/**
 * 与后端 disambiguate_display_names 同规则生成展示名：
 * 唯一名保持原名；重名组内按 id 字典序加 `#k`（k 从 1 起）。
 * **必须按已勾选集合计算**（后端同样只对勾选集合编号），全量集合算出的
 * 编号可能不同（如 3 台同名只勾了 2 台）。
 */
function displayNamesOf(sessions: { id: string; name: string }[]): Map<string, string> {
  const byName = new Map<string, string[]>();
  for (const s of sessions) {
    const list = byName.get(s.name) ?? [];
    list.push(s.id);
    byName.set(s.name, list);
  }
  const out = new Map<string, string>();
  for (const s of sessions) {
    const ids = (byName.get(s.name) ?? []).slice().sort();
    out.set(s.id, ids.length === 1 ? s.name : `${s.name}#${ids.indexOf(s.id) + 1}`);
  }
  return out;
}

/** 绑定资源的展示名（用于运行状态/提示）。 */
const boundResourceName = computed(() => {
  if (bastionMode.value) {
    const id = config.value.resourceId;
    if (!id) return "";
    const name = sshSessions.value.find((s) => s.id === id)?.name ?? "(会话已删除)";
    return `堡垒机 · ${name}`;
  }
  if (multiMode.value) {
    const ids = config.value.resourceIds ?? [];
    if (ids.length === 0) return "";
    // 按勾选集合计算带后缀的目标名（与确认卡片 / tools/list enum 完全一致）。
    const pool: { id: string; name: string }[] = isSsh.value
      ? sshSessions.value
      : dbProfiles.value;
    const selected = ids
      .map((id) => pool.find((r) => r.id === id))
      .filter((r): r is { id: string; name: string } => !!r);
    const names = displayNamesOf(selected);
    const labels = ids.map((id) => {
      const base = names.get(id) ?? (isSsh.value ? "(会话已删除)" : "(连接已删除)");
      return isDb.value && readOnlyIdSet.value.has(id) ? `${base}[只读]` : base;
    });
    return isSsh.value
      ? `多机模式 · 已授权 ${ids.length} 台：${labels.join("、")}`
      : `多会话模式 · 已授权 ${ids.length} 个连接：${labels.join("、")}`;
  }
  const id = config.value.resourceId;
  if (!id) return "";
  if (isSsh.value && terminalBound.value) {
    const t = terminalsStore.tabs.find((tab) => tab.instanceId === id);
    if (!t) return "(终端已关闭)";
    return `终端 · ${t.displayTitle} (${t.session.host}:${t.session.port})`;
  }
  if (isSsh.value) {
    return sshSessions.value.find((s) => s.id === id)?.name ?? "(会话已删除)";
  }
  if (isFile.value) {
    return fileAccounts.value.find((a) => a.id === id)?.name ?? "(账号已删除)";
  }
  return dbProfiles.value.find((p) => p.id === id)?.name ?? "(连接已删除)";
});

/** 完整 MCP 端点 URL（Streamable HTTP 用 Authorization 头鉴权，URL 不带 token）。 */
const fullUrl = computed(() => {
  if (!status.value.running) return "";
  // 绑定地址是 0.0.0.0（对所有网卡监听）时，0.0.0.0 不是合法客户端目的地
  // （多数系统上连接 0.0.0.0 失败或行为未定义），展示为 127.0.0.1 才是实际可用地址。
  const host = status.value.host === "0.0.0.0" ? "127.0.0.1" : status.value.host;
  return `http://${host}:${status.value.port}/mcp`;
});

/** 客户端配置 JSON（一键复制）。 */
const clientConfig = computed(() => {
  if (!fullUrl.value) return "";
  const serverKey = isSsh.value ? "x-term-ssh" : isFile.value ? "x-term-file" : "x-term-db";
  const cfg: Record<string, unknown> = {
    mcpServers: {
      [serverKey]: { url: fullUrl.value },
    },
  };
  if (config.value.token) {
    (cfg.mcpServers as Record<string, Record<string, unknown>>)[serverKey].headers = {
      Authorization: `Bearer ${config.value.token}`,
    };
  }
  return JSON.stringify(cfg, null, 2);
});

/** 绑定资源 / 地址 / 端口 改动后，若服务在运行，需提示重启。 */
const needsRestart = computed(() => status.value.running);

async function loadResources() {
  if (isSsh.value) {
    if (!sessions.loaded) {
      try {
        await sessions.load();
      } catch {
        /* ignore */
      }
    }
    sshSessions.value = sessions.sessions.filter(
      (s) => s.protocol === "ssh" || !s.protocol,
    );
  } else if (isFile.value) {
    try {
      // 各协议账号都可作为 File MCP 的目标（后端按账号类型建立连接）。
      fileAccounts.value = await fileAccountList();
    } catch (e) {
      ElMessage.error("加载文件账号列表失败：" + String(e));
    }
  } else {
    try {
      dbProfiles.value = await dbListProfiles();
    } catch (e) {
      ElMessage.error("加载数据库连接列表失败：" + String(e));
    }
  }
}

/** DB MCP：选择 profile 后临时连接获取数据库列表。
 *  快速切换 profile 时用序号丢弃过期响应，避免先发起的慢请求覆盖新选择的结果。 */
let dbListSeq = 0;
async function loadDatabases(profileId: string) {
  const seq = ++dbListSeq;
  if (!profileId) {
    if (seq === dbListSeq) databases.value = [];
    return;
  }
  loadingDbs.value = true;
  try {
    const connId = await dbConnect(profileId);
    try {
      const dbs = await dbListDatabases(connId);
      if (seq === dbListSeq) databases.value = dbs;
    } finally {
      await dbDisconnect(connId).catch(() => {});
    }
  } catch {
    if (seq !== dbListSeq) return;
    // 连接失败（服务不可达等）：清空列表，用户可手动输入。
    databases.value = [];
  } finally {
    if (seq === dbListSeq) loadingDbs.value = false;
  }
}

/**
 * 模式 / 绑定方式切换（下拉框）。
 *
 * 组合映射：
 * - config  → resourceMode="bound" + boundSource="config"
 * - terminal→ resourceMode="bound" + boundSource="terminal"
 * - multi   → resourceMode="multi"（SSH / DB；勾选集合另选）
 * - client  → resourceMode="client"（忽略绑定）
 *
 * 规则：
 * - config ↔ terminal ↔ multi 的 id 空间不同（单选/多选），清空 resourceId 重选；
 *   config ↔ terminal 运行中可热切换（`mcp_rebind`）；multi 的勾选集合变更走
 *   `mcp_rebind_multi` 热切换。
 * - 涉及 client / multi 的模式切换不能热切换（后端 resource_mode 启动时固化），
 *   提示重启。
 */
async function onModeChange(value: string | number | boolean) {
  const next =
    value === "client"
      ? "client"
      : value === "multi"
        ? "multi"
        : value === "bastion"
          ? "bastion"
          : value === "terminal"
            ? "terminal"
            : "config";
  if (next === mode.value) return;
  const prev = mode.value;
  config.value.resourceMode =
    next === "client"
      ? "client"
      : next === "multi"
        ? "multi"
        : next === "bastion"
          ? "bastion"
          : "bound";
  config.value.boundSource = next === "terminal" ? "terminal" : "config";
  if (prev !== "client" && next !== "client") {
    // 单选 / 多选的 id 空间不同，清空重选。
    config.value.resourceId = undefined;
  }
  if (
    next === "client" ||
    prev === "client" ||
    next === "multi" ||
    prev === "multi" ||
    next === "bastion" ||
    prev === "bastion"
  ) {
    // 涉及客户端直连 / 多机 / 堡垒机：resource_mode 启动时固化，需重启生效。
    await saveConfigAndMaybeWarn();
  } else {
    await saveConfigAndMaybeWarn({ hotRebind: true });
  }
}

/** 多会话勾选/只读热切换进行中，防快速连点引发并发乱序回写。 */
const multiSaving = ref(false);

/** 多机 / 多会话模式勾选变更：保存配置；运行中热切换（mcp_rebind_multi）即时生效。 */
async function onMachinesChange() {
  if (multiSaving.value) return;
  multiSaving.value = true;
  try {
    if (isDb.value) {
      const allowed = new Set(config.value.resourceIds ?? []);
      const nextRo = (config.value.readOnlyResourceIds ?? []).filter((id) => allowed.has(id));
      config.value.readOnlyResourceIds = nextRo.length ? nextRo : undefined;
    }
    await saveConfigAndMaybeWarn({ hotRebindMulti: true });
  } finally {
    multiSaving.value = false;
  }
}

/** 切换多会话单个数据库连接的只读保护：保存配置并热切换即时生效。 */
async function toggleDbReadOnly(id: string, readOnly: boolean) {
  if (multiSaving.value) return;
  multiSaving.value = true;
  try {
    const cur = new Set(config.value.readOnlyResourceIds ?? []);
    if (readOnly) cur.add(id);
    else cur.delete(id);
    const allowed = new Set(config.value.resourceIds ?? []);
    const next = [...cur].filter((x) => allowed.has(x));
    config.value.readOnlyResourceIds = next.length ? next : undefined;
    await saveConfigAndMaybeWarn({ hotRebindMulti: true });
  } finally {
    multiSaving.value = false;
  }
}

/** 绑定资源变更处理。 */
async function onResourceChange() {
  // 仅 DB kind：加载该 profile 的数据库列表。
  if (props.kind === "db" && config.value.resourceId) {
    await loadDatabases(config.value.resourceId);
  }
  await saveConfigAndMaybeWarn({ hotRebind: true });
}

/**
 * 绑定/地址/端口改动后保存配置。
 *
 * `hotRebind`：单选绑定类改动在服务运行中尝试热切换（`mcp_rebind`，立即生效
 * 无需重启）；`hotRebindMulti`：多机勾选集合改动走 `mcp_rebind_multi` 热切换；
 * 未传则按原有行为提示"需重启生效"。
 *
 * 保存失败时把内存配置回滚到最近一次成功保存的快照（见 [`rollbackConfig`]），
 * 避免 UI 显示新值而 mcp.json 仍是旧值的前后端不一致。
 *
 * @returns 是否保存成功（false 时调用方应中止后续依赖新配置的操作，如启动）。
 */
async function saveConfigAndMaybeWarn(opts?: {
  hotRebind?: boolean;
  hotRebindMulti?: boolean;
}): Promise<boolean> {
  try {
    await mcp.saveConfig(props.kind);
    lastSaved = { ...config.value };
    if (!needsRestart.value) return true;
    if (opts?.hotRebindMulti && multiMode.value) {
      const ids = config.value.resourceIds ?? [];
      if (ids.length === 0) {
        // 清空勾选：运行中的集合保持旧值，重新勾选后即时生效。
        ElMessage.info(`已保存。请勾选${multiTargetNoun.value}，勾选后将即时生效。`);
        return true;
      }
      try {
        const roIds = isDb.value ? (config.value.readOnlyResourceIds ?? []) : undefined;
        const applied = await mcp.rebindMulti(props.kind, ids, roIds);
        // 区分"已即时生效"与"仅保存"（服务未运行或以其它模式运行），
        // 避免在 bound/client 模式运行中调整勾选时误导用户。
        if (applied) {
          ElMessage.success(`${isSsh.value ? "机器" : "连接"}配置已即时生效`);
        } else ElMessage.info("配置已保存，服务（重）启动后生效");
      } catch (e) {
        ElMessage.warning("热切换失败，重启服务后生效：" + String(e));
      }
      return true;
    }
    if (opts?.hotRebind) {
      if (!config.value.resourceId) {
        // 切换绑定类型后尚未选择新资源：运行中的绑定保持旧值，重选后即时生效。
        ElMessage.info("已保存。请选择新的绑定资源，选择后将即时生效。");
        return true;
      }
      try {
        await mcp.rebind(props.kind, boundSource.value, config.value.resourceId);
        ElMessage.success("绑定已即时生效");
      } catch (e) {
        ElMessage.warning("热切换失败，重启服务后生效：" + String(e));
      }
      return true;
    }
    ElMessage.warning("配置已保存，需重启该 MCP 服务才能生效。");
    return true;
  } catch (e) {
    rollbackConfig();
    ElMessage.error("保存配置失败：" + String(e));
    return false;
  }
}

/** 最近一次成功保存/加载的配置副本：保存失败时用它回滚内存配置。 */
let lastSaved: McpInstanceConfig | null = null;

/** 把内存配置回滚到最近一次成功保存的状态（与 mcp.json 保持一致）。 */
function rollbackConfig() {
  if (lastSaved) Object.assign(config.value, lastSaved);
}

/**
 * 字段值变化统一保存处理器（绑定库 / 监听地址 / 端口 / 执行日志开关）。
 *
 * 这些控件的 @change 会把控件值作为第一个参数传入；若直接把
 * saveConfigAndMaybeWarn 绑到 @change，事件值会被误当作 options 对象，
 * `opts?.hotRebind` 恒为 undefined，所有改动都落入"需重启生效"分支。
 * 这里显式忽略事件值。
 */
function onFieldChange() {
  void saveConfigAndMaybeWarn();
}

/** 运行模式切换：保存配置（后端立即生效，无需重启）。 */
async function saveRunMode() {
  try {
    await mcp.saveConfig(props.kind);
    lastSaved = { ...config.value };
    const label =
      RUN_MODE_OPTIONS.find((o) => o.value === config.value.runMode)?.label ?? "手动运行";
    ElMessage.success(`已切换为「${label}」`);
  } catch (e) {
    rollbackConfig();
    ElMessage.error("保存失败：" + String(e));
  }
}

/** 「连接保持」时长：保存配置（后端立即生效，无需重启）。 */
async function saveConnKeep() {
  try {
    await mcp.saveConfig(props.kind);
    lastSaved = { ...config.value };
    ElMessage.success(
      config.value.baseIdleMinutes === 0
        ? "已设为不保持：连接用完即断（即时生效）"
        : `连接保持已更新为 ${config.value.baseIdleMinutes} 分钟（即时生效）`,
    );
  } catch (e) {
    rollbackConfig();
    ElMessage.error("保存失败：" + String(e));
  }
}

/** 「暴露本地技能」开关：保存配置（后端立即生效，无需重启）。 */
async function saveExposeSkills() {
  try {
    await mcp.saveConfig(props.kind);
    lastSaved = { ...config.value };
    ElMessage.success(
      config.value.exposeSkills ? "已开放本地技能（即时生效）" : "已关闭本地技能（即时生效）",
    );
  } catch (e) {
    rollbackConfig();
    ElMessage.error("保存失败：" + String(e));
  }
}

async function start() {
  // 多机 / 多会话模式：勾选集合非空即可（无单选 resourceId）。
  if (multiMode.value) {
    if ((config.value.resourceIds?.length ?? 0) === 0) {
      ElMessage.warning(`${multiModeLabel.value}请先勾选至少${multiTargetUnit.value}`);
      return;
    }
  } else if (!clientMode.value && !config.value.resourceId) {
    const resName = terminalBound.value
      ? "终端标签页"
      : bastionMode.value
        ? "堡垒机会话配置"
          : isSsh.value
            ? "SSH 会话"
            : isFile.value
              ? "文件账号"
              : "数据库连接";
    ElMessage.warning(`请先选择一个${resName}，或选择「客户端直连」模式`);
    return;
  }
  if (!config.value.token) {
    ElMessage.warning("请先生成 token 再启动");
    return;
  }
  // 先把当前 host/port/resourceId/resourceMode/boundSource 落盘，再用配置启动。
  // 保存失败必须中止启动：否则后端用内存里的旧配置启动，UI 却按新配置展示，
  // 前后端不一致。
  const saved = await saveConfigAndMaybeWarn();
  if (!saved) return;
  try {
    const s = await mcp.start(props.kind);
    ElMessage.success(`${title.value} 已启动：${s.host}:${s.port}`);
  } catch (e) {
    ElMessage.error("启动失败：" + String(e));
  }
}

async function stop() {
  try {
    await mcp.stop(props.kind);
    ElMessage.success(`${title.value} 已停止`);
  } catch (e) {
    ElMessage.error("停止失败：" + String(e));
  }
}

async function generateToken() {
  try {
    await mcp.regenerateToken(props.kind);
    ElMessage.success("已生成新 token");
  } catch (e) {
    ElMessage.error("生成 token 失败：" + String(e));
  }
}

async function copy(text: string, label = "已复制") {
  if (!text) return;
  try {
    await navigator.clipboard.writeText(text);
    ElMessage.success(label);
  } catch {
    ElMessage.error("复制失败");
  }
}

onMounted(async () => {
  // 记录已加载的配置作为回滚基准（后续保存失败时恢复到该状态）。
  lastSaved = { ...config.value };
  await loadResources();
  // 仅 DB kind：若已有绑定 profile，加载其数据库列表。
  if (props.kind === "db" && config.value.resourceId) {
    await loadDatabases(config.value.resourceId);
  }
});
</script>

<template>
  <div class="instance-panel">
    <!-- 服务配置 -->
    <div class="form-card">
      <div class="card-head">
        <span class="card-ico"><el-icon><Setting /></el-icon></span>
        <span class="card-title-text">服务配置</span>
        <HelpTip :content="toolHint" />
      </div>

      <!-- 模式 / 绑定方式（SSH 五选一、DB 三选一；File 仅支持绑定模式，隐藏） -->
      <div v-if="!isFile" class="field-row">
        <label class="field-label">
          模式 / 绑定方式
          <HelpTip :content="modeHint" />
        </label>
        <el-select :model-value="mode" class="field-control" @change="onModeChange">
          <el-option
            v-if="isSsh"
            value="terminal"
            label="终端标签页（命令写入终端执行）"
          />
          <el-option
            value="config"
            :label="isSsh ? '会话配置（复用连接执行）' : '会话配置（绑定数据库连接）'"
          />
          <el-option v-if="isSsh" value="multi" label="多机模式（勾选多台，AI 自选目标）" />
          <el-option v-if="isDb" value="multi" label="多会话模式（勾选多个连接，AI 自选数据库）" />
          <el-option v-if="isSsh" value="bastion" label="堡垒机模式（经堡垒机按需进出主机）" />
          <el-option value="client" label="客户端直连（免绑定，调用方传账密）" />
        </el-select>
      </div>

      <!-- 堡垒机模式说明（连接复用/MFA 一次 + 会话机制，详细说明见「模式 / 绑定方式」旁的帮助） -->
      <div v-if="bastionMode" class="compact-hint warn">
        <span>AI 以「会话」进出资产主机（查资产 → 建会话 → 执行 → 关闭）；所有主机会话复用同一条已认证连接，动态口令/MFA 只需在首次连接时输入一次。</span>
      </div>

      <!-- 多机 / 多会话模式说明（单行细提示，详细规则见「模式 / 绑定方式」旁的帮助） -->
      <div v-if="multiMode" class="compact-hint">
        <span v-if="isSsh">调用需传 <code>target</code> 指定目标机器（AI 自行路由，越权将被拒绝）；调整勾选即时生效，切换模式需重启。</span>
        <span v-else>调用需传 <code>target</code> 指定目标数据库连接（AI 自行路由，越权将被拒绝）；跨库联查 / 搬运数据由 AI 分别对各连接调用。调整勾选即时生效，切换模式需重启。</span>
      </div>

      <!-- 多机模式：勾选授权机器集合 -->
      <div v-if="multiMode && isSsh" class="field-row">
        <label class="field-label">
          授权机器（多选）
          <HelpTip :content="machinesHint" />
          <span class="required">*</span>
        </label>
        <el-select
          v-model="selectedIds"
          multiple
          filterable
          placeholder="勾选授权给外部 AI 的机器（至少一台）"
          class="field-control"
          :disabled="!hasResources"
          @change="onMachinesChange"
        >
          <el-option
            v-for="s in sshSessions"
            :key="s.id"
            :label="`${s.name} (${s.host}:${s.port})`"
            :value="s.id"
          />
        </el-select>
      </div>

      <!-- 多会话模式（DB）：勾选授权的数据库连接集合（仅 MySQL / PostgreSQL） -->
      <div v-if="multiMode && isDb" class="field-row">
        <label class="field-label">
          授权数据库连接（多选）
          <HelpTip :content="databasesHint" />
          <span class="required">*</span>
        </label>
        <el-select
          v-model="selectedIds"
          multiple
          filterable
          placeholder="勾选授权给外部 AI 的数据库连接（至少一个，仅 MySQL / PostgreSQL）"
          class="field-control"
          :disabled="!hasResources || multiSaving"
          @change="onMachinesChange"
        >
          <el-option
            v-for="p in mcpDbProfiles"
            :key="p.id"
            :label="dbProfileLabel(p)"
            :value="p.id"
          />
        </el-select>
      </div>

      <!-- 多会话模式（DB）：逐连接开关只读保护（如生产库只读 + 测试库可写） -->
      <div v-if="multiMode && isDb && selectedDbItems.length" class="field-row ro-row">
        <label class="field-label">
          单连接只读保护
          <HelpTip content="开启只读后，对该连接仅允许只读 SQL 查询与 export_sql；任何写语句与 source_sql 都会在后端直接拦截（任何运行模式均不可绕过）。调整后即时生效。" />
        </label>
        <div class="ro-list">
          <div v-for="item in selectedDbItems" :key="item.id" class="ro-item">
            <div class="ro-meta">
              <span class="ro-name">{{ item.displayName }}</span>
              <span v-if="item.meta" class="ro-sub">{{ item.meta }}</span>
            </div>
            <div class="ro-ctrl">
              <el-tag v-if="item.readOnly" type="info" size="small" effect="plain">只读</el-tag>
              <el-switch
                :model-value="item.readOnly"
                size="small"
                :disabled="multiSaving"
                @change="(v: string | number | boolean) => toggleDbReadOnly(item.id, Boolean(v))"
              />
            </div>
          </div>
        </div>
      </div>

      <!-- 直连模式安全提示（单行细提示，详细说明见「模式 / 绑定方式」旁的帮助） -->
      <div v-if="clientMode" class="compact-hint">
        <span>调用方在工具参数中传 <code>host</code> / <code>port</code> / <code>username</code> / <code>password</code>，凭据仅本次调用有效、不存储不落日志；切换本模式需重启生效。</span>
      </div>

      <!-- 绑定资源（仅单选绑定模式；多机模式用上方的多选集合） -->
      <div v-if="!clientMode && !multiMode" class="field-row">
        <label class="field-label">
          绑定{{
            terminalBound
              ? "终端标签页"
              : bastionMode
                ? "堡垒机会话配置（SSH 会话）"
                : isSsh
                  ? "SSH 会话"
                  : isFile
                    ? "文件账号"
                    : "数据库连接"
          }}
          <span class="required">*</span>
        </label>
        <el-select
          v-model="config.resourceId"
          :placeholder="`选择${terminalBound ? '一个已打开的终端标签页' : bastionMode ? '一个堡垒机会话配置（即堡垒机服务器的 SSH 会话）' : isSsh ? '一个 SSH 会话' : isFile ? '一个文件账号' : '一个数据库连接'}`"
          filterable
          class="field-control"
          :disabled="!hasResources"
          @change="onResourceChange"
        >
          <template v-if="isSsh && terminalBound">
            <el-option-group label="已打开的终端（在线）">
              <el-option
                v-for="t in terminalOptions"
                :key="t.instanceId"
                :label="`${t.displayTitle} (${t.session.host}:${t.session.port})`"
                :value="t.instanceId"
                :disabled="t.disconnected || t.connecting"
              />
            </el-option-group>
          </template>
          <template v-else-if="isSsh">
            <el-option
              v-for="s in sshSessions"
              :key="s.id"
              :label="`${s.name} (${s.host}:${s.port})`"
              :value="s.id"
            />
          </template>
          <template v-else-if="isFile">
            <el-option
              v-for="a in fileAccounts"
              :key="a.id"
              :label="fileAccountLabel(a)"
              :value="a.id"
            />
          </template>
          <template v-else>
            <el-option
              v-for="p in dbProfiles"
              :key="p.id"
              :label="`${p.name} (${p.host}:${p.port})`"
              :value="p.id"
            />
          </template>
        </el-select>
      </div>

      <!-- 堡垒机模式：登录后命令 + 会话回收（中间的「连接保持」对会话配置 / 多机模式同样适用） -->
      <div v-if="bastionMode" class="field-row">
        <label class="field-label">
          登录后命令
          <HelpTip content="AI 进入目标主机后自动执行一次的命令，如 sudo su -（提权到 root 登录 shell）；之后的命令都在该上下文中执行。留空 = 不执行。要求无需交互输入：提权请给该账号配置免密 sudo（NOPASSWD），否则会因等待密码而超时报错。改动需重启服务生效。" />
        </label>
        <el-input
          v-model="config.postLoginCommand"
          placeholder="如 sudo su -（留空则不执行）"
          clearable
          class="field-control"
          @change="onFieldChange"
        />
      </div>

      <!-- 连接保持（会话配置 / 多机：exec 连接缓存；堡垒机：基础连接）。保存即生效，无需重启 -->
      <div v-if="connKeepVisible" class="field-row">
        <label class="field-label">
          连接保持（分钟）
          <HelpTip :content="connKeepHint" />
        </label>
        <el-input-number
          v-model="config.baseIdleMinutes"
          :min="0"
          :max="1440"
          :step="5"
          controls-position="right"
          class="field-control"
          @change="saveConnKeep"
        />
      </div>

      <div v-if="bastionMode" class="field-row">
        <label class="field-label">
          会话空闲回收（分钟）
          <HelpTip content="目标主机会话超过该时长无活动时自动断开回收，防止 AI 遗忘关闭占满堡垒机连接数。0 = 不自动回收。改动需重启服务生效。" />
        </label>
        <el-input-number
          v-model="config.idleTimeoutMinutes"
          :min="0"
          :max="240"
          :step="5"
          controls-position="right"
          class="field-control"
          @change="onFieldChange"
        />
      </div>

      <!-- DB MCP：绑定具体数据库（仅 db kind + 单选绑定模式；多会话模式各连接用自己的默认库） -->
      <div v-if="isDb && !clientMode && !multiMode" class="field-row">
        <label class="field-label">
          绑定数据库（可选）
          <HelpTip content="选择后，exec_sql 将只在该库上执行（外部 AI 工具描述中会注明库名）。若连接不可达，可手动输入库名。" />
        </label>
        <el-select
          v-model="config.boundDatabase"
          placeholder="不选则使用连接默认库；可选择或手动输入"
          filterable
          allow-create
          clearable
          class="field-control"
          :loading="loadingDbs"
          :disabled="!config.resourceId"
          @change="onFieldChange"
        >
          <el-option v-for="db in databases" :key="db" :label="db" :value="db" />
        </el-select>
      </div>
      <div v-if="!clientMode && !hasResources" class="compact-hint warn">
        <span>{{
          terminalBound
            ? "暂无已打开的 SSH 终端，请先在终端页打开一个终端（可嵌套登录后绑定该终端）"
            : isDb && multiMode
              ? "暂无可用的数据库连接（多会话模式仅支持 MySQL / PostgreSQL），请先在数据库页创建"
              : `暂无可用${isSsh ? "SSH 会话" : isFile ? "文件账号" : "数据库连接"}，请先在对应页面创建${isFile ? "" : "，或选择「客户端直连」模式"}`
        }}</span>
      </div>

      <!-- 监听地址 + 端口 -->
      <div class="addr-row">
        <div class="field-row flex1">
          <label class="field-label">
            监听地址
            <HelpTip content="默认 127.0.0.1（仅本机）。可改为 0.0.0.0 或局域网 IP（如 192.168.x.x），供局域网内其他机器连接。" />
          </label>
          <el-input v-model="config.host" placeholder="127.0.0.1" class="field-control mono-input" @change="onFieldChange" />
        </div>
        <div class="field-row port-field">
          <label class="field-label">端口</label>
          <el-input-number
            v-model="config.port"
            :min="1"
            :max="65535"
            controls-position="right"
            class="field-control"
            @change="onFieldChange"
          />
        </div>
      </div>
      <!-- 对外监听提示：0.0.0.0 对所有网卡开放，局域网内持有 token 者均可调用 -->
      <div v-if="config.host === '0.0.0.0'" class="compact-hint warn">
        <span>0.0.0.0 表示监听所有网卡，局域网内其他机器可通过本机 IP 连接（请妥善保管 token）。</span>
      </div>
    </div>

    <!-- 运行状态 + 启停 -->
    <div class="form-card">
      <div class="card-head">
        <span class="card-ico"><el-icon><SwitchButton /></el-icon></span>
        <span class="card-title-text">运行状态</span>
        <div class="head-actions">
          <el-button :icon="'Refresh'" size="small" @click="mcp.refresh(kind)">刷新</el-button>
          <el-button
            v-if="!status.running"
            type="primary"
            :icon="'VideoPlay'"
            size="small"
            :loading="loading"
            @click="start"
          >
            启动服务
          </el-button>
          <el-button
            v-else
            type="danger"
            :icon="'VideoPause'"
            size="small"
            :loading="loading"
            @click="stop"
          >
            停止
          </el-button>
        </div>
      </div>

      <!-- 状态 hero：运行/停止 + 绑定摘要 -->
      <div class="status-hero" :class="status.running ? 'is-on' : 'is-off'">
        <StatusDot
          :tone="status.running ? 'success' : 'info'"
          :size="10"
          :pulse="status.running"
        />
        <div class="hero-text">
          <span class="hero-state">{{ status.running ? "运行中" : "已停止" }}</span>
          <span class="hero-desc">
            <template v-if="status.running">
              {{
                clientMode
                  ? "客户端直连模式 · 未绑定实例"
                  : bastionMode
                    ? `堡垒机模式 · ${boundResourceName || "未绑定堡垒机"}`
                    : multiMode
                      ? boundResourceName || `${multiModeLabel} · 未勾选${multiTargetNoun}`
                      : `已绑定 · ${boundResourceName || "—"}`
              }}
            </template>
            <template v-else>完成配置后点击「启动服务」对外提供调用</template>
          </span>
        </div>
      </div>

      <!-- 端点地址 -->
      <div v-if="status.running" class="endpoint-row">
        <span class="endpoint-tag">SSE</span>
        <code class="endpoint-url">{{ fullUrl }}</code>
        <el-tooltip content="复制端点地址" placement="top">
          <el-button :icon="'CopyDocument'" link size="small" @click="copy(fullUrl, '已复制端点地址')" />
        </el-tooltip>
      </div>

      <!-- 运行模式（与 AI 助手执行模式一致：手动 / 白名单 / 自动 / 完全访问；
           各模式的说明放在下拉选项内，行内只留标题，保持界面简洁） -->
      <div class="switch-row">
        <div class="switch-info">
          <div class="switch-title">
            运行模式
            <HelpTip :content="runModeHint" />
          </div>
        </div>
        <el-select
          :model-value="config.runMode"
          size="small"
          class="runmode-select"
          popper-class="runmode-pop"
          style="width: 118px"
          @change="
            (v: 'manual' | 'whitelist' | 'auto' | 'full') => {
              config.runMode = v;
              saveRunMode();
            }
          "
        >
          <el-option
            v-for="opt in runModeOptions"
            :key="opt.value"
            :value="opt.value"
            :label="opt.label"
          >
            <div class="runmode-option">
              <span>{{ opt.label }}</span>
              <span class="runmode-desc">{{ opt.desc }}</span>
            </div>
          </el-option>
        </el-select>
      </div>

      <!-- 执行日志开关 -->
      <div class="switch-row">
        <div class="switch-info">
          <div class="switch-title">
            记录执行日志
            <HelpTip :content="logHint" />
          </div>
        </div>
        <el-switch v-model="config.enableLog" @change="onFieldChange" />
      </div>

      <!-- 暴露本地技能：把「设置 › AI › 技能」配置的技能库开放给外部 MCP 客户端
           （list_skills / load_skill 工具 + 资源 + 提示词）。保存即生效，无需重启 -->
      <div class="switch-row">
        <div class="switch-info">
          <div class="switch-title">
            暴露本地技能
            <HelpTip :content="skillsHint" />
          </div>
        </div>
        <el-switch v-model="config.exposeSkills" @change="saveExposeSkills" />
      </div>
    </div>

    <!-- 访问令牌 -->
    <div class="form-card">
      <div class="card-head">
        <span class="card-ico"><el-icon><Key /></el-icon></span>
        <span class="card-title-text">访问令牌 (Token)</span>
        <HelpTip>
          <template #content>
            外部客户端请求时需在 Header 携带
            <code>Authorization: Bearer &lt;token&gt;</code>，或在 URL 加
            <code>?token=&lt;token&gt;</code>。
          </template>
        </HelpTip>
      </div>
      <div class="token-row">
        <el-input
          :model-value="config.token ?? ''"
          placeholder="点击生成 token"
          readonly
          size="small"
          class="token-input"
        >
          <template #prefix><el-icon><Key /></el-icon></template>
        </el-input>
        <el-button type="primary" :icon="'Refresh'" size="small" @click="generateToken">
          {{ config.token ? "重新生成" : "生成 Token" }}
        </el-button>
        <el-button
          v-if="config.token"
          :icon="'CopyDocument'"
          size="small"
          @click="copy(config.token, '已复制 token')"
        >
          复制
        </el-button>
      </div>
      <!-- 安全警告：保持直接展示，不收进 tooltip -->
      <div class="compact-hint warn token-warn">
        <el-icon class="warn-ico"><WarningFilled /></el-icon>
        <span>妥善保管 token：任何持有该 token 的客户端均可调用本服务执行操作。</span>
      </div>
    </div>

    <!-- 客户端配置示例 -->
    <div class="form-card">
      <div class="card-head">
        <span class="card-ico"><el-icon><Document /></el-icon></span>
        <span class="card-title-text">客户端配置示例</span>
        <HelpTip content="将以下配置加入 Claude Desktop 的 claude_desktop_config.json（或 Cursor 的 MCP 设置）。需先启动服务并生成 token。" />
      </div>
      <div v-if="!status.running || !config.token" class="compact-hint">
        请先完成配置（{{ clientMode ? "直连模式无需绑定实例" : multiMode ? "勾选授权机器" : "绑定资源" }}）、生成 token 并启动服务，配置将自动生成。
      </div>
      <div v-else class="json-block">
        <div class="json-head">
          <span class="json-dots"><i class="jd-r" /><i class="jd-y" /><i class="jd-g" /></span>
          <span class="json-name">mcp-client-config.json</span>
          <el-button :icon="'CopyDocument'" size="small" text bg @click="copy(clientConfig, '已复制配置 JSON')">
            复制配置
          </el-button>
        </div>
        <pre class="config-json">{{ clientConfig }}</pre>
      </div>
    </div>
  </div>
</template>

<style scoped lang="scss">
.instance-panel {
  display: flex;
  flex-direction: column;
  gap: 10px;
  padding: 2px 2px 8px;
}

/* --- 卡片 --- */
.form-card {
  background: var(--el-bg-color-overlay);
  border: 1px solid var(--el-border-color-lighter);
  border-radius: var(--app-radius-lg);
  padding: 12px 14px 14px;
  box-shadow: var(--app-shadow-1);
}

/* 卡片头：图标徽标 + 标题（+ 右侧动作） */
.card-head {
  display: flex;
  align-items: center;
  gap: 8px;
  padding-bottom: 7px;
  margin-bottom: 12px;
  border-bottom: 1px solid var(--el-border-color-lighter);
}
.card-ico {
  width: 20px;
  height: 20px;
  border-radius: var(--app-radius-sm);
  display: inline-flex;
  align-items: center;
  justify-content: center;
  font-size: 12px;
  flex-shrink: 0;
  color: var(--el-color-primary);
  background: var(--el-color-primary-light-9);
}
.card-title-text {
  font-size: 13px;
  font-weight: 600;
  letter-spacing: 0.2px;
  color: var(--el-text-color-primary);
}
.head-actions {
  margin-left: auto;
  display: flex;
  gap: 8px;
}

/* --- 表单字段 --- */
.field-row {
  display: flex;
  flex-direction: column;
  gap: 5px;
  margin-bottom: 12px;
}
.field-label {
  font-size: 12px;
  color: var(--el-text-color-regular);
  font-weight: 500;
  display: flex;
  align-items: center;
  gap: 4px;
}
.required {
  color: var(--el-color-danger);
}
.field-control {
  width: 100%;
}
.mono-input :deep(input) {
  font-family: var(--app-font-mono);
  font-size: 12px;
}
.addr-row {
  display: flex;
  gap: 12px;
}
.addr-row .flex1 {
  flex: 1;
}
.addr-row .field-row {
  margin-bottom: 8px;
}
.port-field {
  max-width: 160px;
}

/* 单行细提示（替代大块 el-alert）：默认次要灰、warn 为警示色；详细说明收在 HelpTip 悬浮里 */
.compact-hint {
  display: flex;
  align-items: flex-start;
  gap: 5px;
  font-size: 12px;
  line-height: 1.6;
  color: var(--el-text-color-secondary);
  margin-bottom: 10px;
}
.compact-hint code {
  background: var(--el-fill-color-light);
  padding: 0 3px;
  border-radius: var(--app-radius-xs);
  font-family: var(--app-font-mono);
  font-size: 11px;
}
.compact-hint.warn {
  color: var(--el-color-warning);
}
.compact-hint .warn-ico {
  font-size: 13px;
  flex-shrink: 0;
  margin-top: 1px;
}

/* --- 状态 hero --- */
.status-hero {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 10px 12px;
  border-radius: var(--app-radius-md);
  margin-bottom: 10px;
  border: 1px solid var(--el-border-color-lighter);
  background: var(--el-fill-color-light);
  transition: background 0.25s, border-color 0.25s;
}
.status-hero.is-on {
  border-color: var(--el-color-success-light-7);
  background: var(--el-color-success-light-9);
}
.hero-text {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
}
.hero-state {
  font-size: 13px;
  font-weight: 600;
  line-height: 1.2;
  color: var(--el-text-color-primary);
}
.is-on .hero-state {
  color: var(--el-color-success);
}
.hero-desc {
  font-size: 12px;
  color: var(--el-text-color-secondary);
  line-height: 1.4;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

/* --- 端点行 --- */
.endpoint-row {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-bottom: 10px;
  min-width: 0;
}
.endpoint-tag {
  font-size: 10px;
  font-weight: 700;
  letter-spacing: 0.5px;
  padding: 2px 6px;
  border-radius: var(--app-radius-xs);
  flex-shrink: 0;
  font-family: var(--app-font-mono);
  color: var(--el-color-primary);
  background: var(--el-color-primary-light-9);
  border: 1px solid var(--el-color-primary-light-8);
  user-select: none;
}
.endpoint-url {
  font-family: var(--app-font-mono);
  font-size: 13px;
  color: var(--el-color-primary);
  word-break: break-all;
  min-width: 0;
}

/* --- 开关行 --- */
.switch-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  padding: 9px 0;
  border-top: 1px dashed var(--el-border-color-lighter);
}
.switch-row:first-of-type {
  border-top: none;
}
.switch-info {
  min-width: 0;
}
.switch-title {
  font-size: 13px;
  font-weight: 500;
  color: var(--el-text-color-primary);
  display: flex;
  align-items: center;
  gap: 4px;
}

/* --- 运行模式下拉项：标签 + 说明纵向两行（与 AI 面板执行模式一致） --- */
.runmode-option {
  display: flex;
  flex-direction: column;
  line-height: 1.4;
  padding: 4px 0;
}
.runmode-option .runmode-desc {
  font-size: 11px;
  color: var(--el-text-color-placeholder);
}
/* 下拉层挂在 body 上：覆盖默认 34px 定高与 nowrap 裁切 */
:global(.runmode-pop .el-select-dropdown__item) {
  height: auto;
  line-height: 1.4;
  white-space: normal;
  padding: 5px 32px 5px 20px;
}
:global(.runmode-pop) {
  max-width: 260px;
}

/* --- 令牌 --- */
.token-row {
  display: flex;
  gap: 8px;
  align-items: center;
}
.token-input {
  flex: 1;
  min-width: 0;
}
.token-input :deep(input) {
  font-family: var(--app-font-mono);
  font-size: 12px;
}
/* token 安全警告：复用 compact-hint，仅补顶部间距、去掉底部间距（卡片末行） */
.token-warn {
  margin-top: 6px;
  margin-bottom: 0;
}

/* --- 客户端配置 JSON 块（迷你终端窗口） --- */
.json-block {
  border-radius: var(--app-radius-md);
  overflow: hidden;
  border: 1px solid var(--app-console-border);
  margin-top: 2px;
}
.json-head {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 5px 8px 5px 10px;
  background: var(--app-console-head);
  border-bottom: 1px solid var(--app-console-border);
}
.json-dots {
  display: inline-flex;
  gap: 5px;
  flex-shrink: 0;
}
.json-dots i {
  width: 10px;
  height: 10px;
  border-radius: 50%;
}
.jd-r { background: var(--app-console-dot-r); }
.jd-y { background: var(--app-console-dot-y); }
.jd-g { background: var(--app-console-dot-g); }
.json-name {
  font-family: var(--app-font-mono);
  font-size: 11px;
  color: var(--app-console-muted);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.json-head .el-button {
  margin-left: auto;
  color: var(--app-console-info);
  background: var(--app-console-border);
  border-color: var(--app-console-btn-border);
}
.json-head .el-button:hover {
  color: var(--app-console-text);
  background: var(--app-console-btn-hover-bg);
  border-color: var(--app-console-btn-hover-border);
}
.config-json {
  background: var(--app-console-bg);
  color: var(--app-console-success);
  padding: 10px 12px;
  font-size: 12px;
  line-height: 1.6;
  overflow: auto;
  margin: 0;
  max-height: 240px;
  font-family: var(--app-font-mono);
}
/* 深色 JSON 块内的细滚动条（与日志面板一致） */
.config-json::-webkit-scrollbar {
  width: var(--app-scrollbar);
}
.config-json::-webkit-scrollbar-thumb {
  background: var(--app-console-scrollbar);
  border-radius: var(--app-radius-xs);
}

/* --- 多会话单连接只读保护列表 --- */
.ro-row {
  align-items: flex-start;
}
.ro-list {
  flex: 1;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 6px 8px;
  border: 1px solid var(--el-border-color-lighter);
  border-radius: var(--app-radius-sm);
  background: var(--el-fill-color-blank);
  max-height: 180px;
  overflow-y: auto;
}
.ro-item {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 3px 4px;
  border-radius: var(--app-radius-xs);
}
.ro-item:hover {
  background: var(--el-fill-color-light);
}
.ro-meta {
  display: flex;
  align-items: baseline;
  gap: 6px;
  min-width: 0;
  overflow: hidden;
}
.ro-name {
  font-size: 12px;
  font-weight: 500;
  color: var(--el-text-color-primary);
  white-space: nowrap;
}
.ro-sub {
  font-size: 11px;
  font-family: var(--app-font-mono);
  color: var(--el-text-color-secondary);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.ro-ctrl {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  flex-shrink: 0;
}
</style>
