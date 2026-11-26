// lrzsz（ZMODEM）传输支持
// ----------------------------------------------------------------------------
// 基于 zmodem.js（FGasper fork）实现 rz 上传 / sz 下载：
// - 所有远端输出字节先喂给 Sentry 检测 ZMODEM 起始序列（ZRQINIT/ZRINIT），
//   非 ZMODEM 数据原样转发到终端（to_terminal），协议期间自动屏蔽回显。
// - 写终端前剥离协议残留（初始 ZRINIT/ZRQINIT 头与触发提示行）：zmodem.js
//   会把触发会话的初始头转发给终端，rz 结束后会留下 "e.**B0100..." 尾巴。
// - 检测到会话后：远端 sz（receive 会话）→ 每个文件解析保存路径后落盘
//   （设置了默认下载目录时直接落盘并自动重命名；多文件会话只选一次目录，
//   后续自动避让重名；单文件弹另存为对话框），
//   并在全局下载列表（transfer store，框架顶部可呼出）记录进度；
//   远端 rz（send 会话）→ 弹文件选择框逐文件流式发送。
//   对话框走无父窗口的自定义命令（api/terminal.ts zmodemPickFiles/
//   zmodemSaveFile/zmodemPickFolder）：带 owner 的原生模态框会禁用主窗口，
//   期间 WebView2 会把光标置为隐藏（弹窗内鼠标不可见），无 owner 则不触发。
// - sender 回调把协议字节写回 SSH channel，并串成 promise 链：
//   上传时等链上的写确认（terminal_write 的 ack 背压）再读下一块，
//   避免无界输入队列把整个文件堆进内存。
// - SSH MCP「终端标签页绑定」模式发起的传输（upload_file / download_file）也走
//   这里的收发逻辑，只是路径由 MCP 调用指定、不弹对话框，结果回报给后端
//   （见下方「MCP 发起的传输」）。
// ----------------------------------------------------------------------------

import { ref } from "vue";
import type { Terminal } from "@xterm/xterm";
import { create, open as openFile, rename, remove, stat } from "@tauri-apps/plugin-fs";
import { ElMessage } from "element-plus";
import { zmodemPickFiles, zmodemPickFolder, zmodemSaveFile } from "@/api/terminal";
import { mcpZmodemReport, mcpZmodemTake, type McpZmodemClaim } from "@/api/mcp";
import { configuredDownloadDir, uniquePathIn, usableDownloadDir } from "@/utils/downloadPath";
import { useTransferStore } from "@/stores/transfer";
import Zmodem from "zmodem.js";
import type {
  Detection as ZmodemDetection,
  Offer as ZmodemOffer,
  Session as ZmodemSession,
  Transfer as ZmodemTransfer,
} from "zmodem.js";

/** 传输进度（进度浮层展示用）。 */
export interface ZmodemProgress {
  kind: "upload" | "download";
  name: string;
  transferred: number;
  total: number;
}

/** 下载落盘缓冲上限：攒够该字节数再一次性写盘，减少 IPC 次数。 */
const FLUSH_THRESHOLD = 512 * 1024;

/** 上传每次从本地文件读入的块大小（内部会再切成 8KiB 的 ZMODEM 子包）。 */
const READ_CHUNK = 1024 * 1024;

/** 末尾 "*" 暂扣的最长保留时间（见 feed 的旁路分支）。起始序列是连续突发，
 *  静默超过该值即判定为普通输出并补写终端。 */
const CARRY_FLUSH_MS = 50;

// --- 写终端前的 ZMODEM 协议残留过滤 -----------------------------------------
// zmodem.js 的 Sentry 会把触发会话的初始 ZRINIT/ZRQINIT 头「原样送给终端」
//（其源码注释明确如此），而远端 rz 会先在同一行打印 "rz waiting to receive."。
// 上传结束后 shell 提示符用回车覆盖行首，行尾便残留 "e.**B0100000023be50"
// 这类半截文本。协议头对用户无意义，这里在写终端前整段剥掉。

/** HEX 头完整长度：4 字节前缀（** / ZDLE / 'B'）+ 14 字节十六进制。 */
const ZMODEM_HEX_HEADER_LEN = 18;

function isHexDigitByte(b: number): boolean {
  return (
    (b >= 0x30 && b <= 0x39) || // 0-9
    (b >= 0x41 && b <= 0x46) || // A-F
    (b >= 0x61 && b <= 0x66) // a-f
  );
}

/** 从 i 起是否为完整的 ZMODEM HEX 头。 */
function isHexHeaderAt(bytes: number[], i: number): boolean {
  if (
    i + ZMODEM_HEX_HEADER_LEN > bytes.length ||
    bytes[i] !== 0x2a ||
    bytes[i + 1] !== 0x2a ||
    bytes[i + 2] !== 0x18 ||
    bytes[i + 3] !== 0x42
  ) {
    return false;
  }
  for (let j = i + 4; j < i + ZMODEM_HEX_HEADER_LEN; j++) {
    if (!isHexDigitByte(bytes[j])) return false;
  }
  return true;
}

/** 从 i 起到结尾是否只是「可能成长为 HEX 头」的前缀（数据块在头部中途
 *  结束）。调用方暂扣到下一块再判定，避免半截协议头写进终端。
 *  仅 ZDLE 已出现时才暂扣：单独的 "*"/"**" 不足以判定，直接透传，
 *  否则会话结束后的普通输出会一直卡在暂扣里（不再经过本回调）。 */
function isHexHeaderPrefixAt(bytes: number[], i: number): boolean {
  const remain = bytes.length - i;
  if (remain < 3) return false;
  if (bytes[i] !== 0x2a || bytes[i + 1] !== 0x2a || bytes[i + 2] !== 0x18) return false;
  if (remain === 3) return true;
  if (bytes[i + 3] !== 0x42) return false;
  for (let j = i + 4; j < bytes.length; j++) {
    if (!isHexDigitByte(bytes[j])) return false;
  }
  return true;
}

export function useZmodemTransfer(
  getTerm: () => Terminal | null,
  sendRaw: (bytes: Uint8Array) => Promise<void>,
  /**
   * 输出写入钩子（经 Sentry 放行的非协议字节 → 终端渲染）。
   * 默认原样写入；TerminalPane 注入多字符编码（GBK 等）的流式解码。
   */
  writeOutput: (bytes: Uint8Array) => void = (bytes) => {
    getTerm()?.write(bytes);
  },
  /**
   * 终端实例 id：SSH MCP「终端标签页绑定」模式发起的 rz / sz 传输据此向后端认领
   * 登记的请求（路径由 MCP 调用指定）。缺省为空串 = 不认领，一律走交互流程。
   */
  getInstanceId: () => string = () => "",
) {
  /** 是否有进行中的 ZMODEM 会话（用于门控键盘输入）。 */
  const active = ref(false);
  /** 当前传输进度；null 表示尚未开始传输数据。 */
  const progress = ref<ZmodemProgress | null>(null);

  let sentry: InstanceType<typeof Zmodem.Sentry> | null = null;
  let session: ZmodemSession | null = null;

  // --- MCP 发起的传输（SSH MCP「终端标签页绑定」模式的 upload_file / download_file）
  // 后端先登记一个带本地路径的请求，再往终端里写 sz / rz；检测到会话时向后端
  // 认领它：路径按请求来（不弹对话框），结束后把结果回报给后端，由它回给 MCP
  // 客户端。认领不到就是用户自己敲的 rz / sz，走原有的交互流程。
  let mcp: McpZmodemClaim | null = null;
  let mcpReported = false;

  /** 向后端回报 MCP 传输的最终结果；每个请求只报一次。 */
  function finishMcp(ok: boolean, message: string, bytes?: number, path?: string) {
    if (!mcp || mcpReported) return;
    mcpReported = true;
    void mcpZmodemReport(mcp.requestId, { ok, message, bytes, path }).catch(() => {});
  }

  // 发送链：协议字节串行发送并等待写确认，提供背压。
  let writeChain: Promise<void> = Promise.resolve();

  function sender(octets: number[]) {
    const bytes = new Uint8Array(octets);
    writeChain = writeChain.then(() => sendRaw(bytes)).catch(() => {
      // 连接已断开：中止当前会话，让传输流程尽快退出
      // （否则下载的 accept 永久挂起 / 上传把整个文件读完后无意义重发）。
      if (session && !session.aborted()) session.abort();
    });
  }

  /** 等待已入队的发送全部完成（含 SSH 通道写确认）。 */
  function drainWrites(): Promise<void> {
    return writeChain;
  }

  /**
   * 补发强化的 ZMODEM 中止序列（16×CAN + 8×BS）。
   *
   * zmodem.js 的 abort() 只发 5×CAN+5×BS：远端 rz 若正在等 ZFILE 的读取
   * 中途错过前几个 CAN（短突发跨越其读取边界），不会识别为取消，就一直
   * 占着 tty 等文件——表现为终端停在 rz 界面回不到 shell 提示符。更长的
   * 连续 CAN 突发保证远端在任意解析状态下都能识别取消。走 sender() 排入
   * 同一发送链，保证与协议字节的先后顺序。
   */
  function sendHardAbort() {
    const octets: number[] = [];
    for (let i = 0; i < 16; i++) octets.push(0x18); // CAN
    for (let i = 0; i < 8; i++) octets.push(0x08); // BS（擦除 CAN 残留）
    sender(octets);
  }

  /** 取消后的检测抑制窗口：远端残留的 ZMODEM 起始帧（ZRQINIT 重试）在
   *  窗口内不触发新检测，避免"取消后弹框再次弹出"。 */
  let suppressUntil = 0;
  function suppressDetection(ms = 2000) {
    suppressUntil = Date.now() + ms;
  }

  // --- 取消后的静默排空 -------------------------------------------------------
  // 本地 abort() 后 Sentry 立即回到透传模式，而远端 sz/rz 要等收到 CAN
  // 序列并排空网络在途数据后才真正停发——这个窗口内倾泻进来的协议字节
  // （ZDATA 帧、退出信息）会被透传进终端刷成乱码。取消后进入排空模式：
  // 只吞不显，数据流出现静默间隙（远端停发）或超过最长窗口后恢复透传。
  let discarding = false;
  let discardDeadline = 0;
  let discardGapTimer: ReturnType<typeof setTimeout> | null = null;

  /** 进入静默排空模式（取消传输时调用）。 */
  function startDiscard(maxMs = 3000) {
    discarding = true;
    discardDeadline = Date.now() + maxMs;
    armDiscardGap();
  }

  /** 每收到一段数据重新计时；间隔超时视为远端已停发，恢复透传。 */
  function armDiscardGap() {
    if (discardGapTimer) clearTimeout(discardGapTimer);
    discardGapTimer = setTimeout(() => {
      discarding = false;
      discardGapTimer = null;
    }, 200);
  }

  /** 排空模式下的吞吐判定：true 表示该段数据应被丢弃。 */
  function shouldDiscard(): boolean {
    if (!discarding) return false;
    if (Date.now() > discardDeadline) {
      // 超过最长排空窗口：强制恢复透传（避免吞掉后续正常输出/提示符）。
      if (discardGapTimer) clearTimeout(discardGapTimer);
      discardGapTimer = null;
      discarding = false;
      return false;
    }
    armDiscardGap();
    return true;
  }

  /** 给会话收尾类调用加超时保护：远端无响应时避免 promise 永远挂起。 */
  function withTimeout<T>(promise: Promise<T>, ms: number): Promise<T | undefined> {
    return Promise.race([
      promise.then((v) => v as T),
      new Promise<undefined>((r) => setTimeout(() => r(undefined), ms)),
    ]);
  }

  /**
   * 会话结束（正常结束 / 取消 / 对方中止）统一回收状态。
   * `aborted`：会话是被中止的（区别于协议正常收尾），决定批量下载的收尾提示。
   */
  function onSessionEnd(aborted = false) {
    active.value = false;
    progress.value = null;
    session = null;
    // MCP 传输：会话结束了却还没报过结果 → 没传完。仍有报价在收尾（刷盘 / 关
    // 句柄）时不在这里下结论，交给它来报——那时成败才有定论。
    if (mcp && !mcpReported && offersInFlight === 0) {
      finishMcp(false, aborted ? "传输被中止" : "传输会话已结束，但文件未传完");
    }
    // 批量下载的汇总提示兜底：files_remaining 缺失/不准时按预期数触发不了，
    // 中途失败/取消的批次也需要一条收尾提示（reset 已先复位批量状态，不会
    // 在连接重绑时误报）。
    showBatchSummary(aborted ? "aborted" : "ended");
    lastActivityAt = Date.now();
    if (closeWatchdog) {
      clearTimeout(closeWatchdog);
      closeWatchdog = null;
    }
  }

  // ---------------------------------------------------------------------------
  // 下载：远端 sz → 我们
  // ---------------------------------------------------------------------------

  /** 最近一次会话活动（收到 offer / 数据 / 结束）的时刻：判定对端是否已卡死。 */
  let lastActivityAt = 0;

  /** 收尾看门狗（下载侧）：远端 sz 发完文件后应发 ZFIN，zmodem.js 的
   *  Receive 会话会自动回 ZFIN、收到 OO 后触发 session_end。对端卡死时
   *  session_end 永不到来，active 会永久为 true 把键盘门控住——这里兜底
   *  强制中止。出现任何新活动（新 offer / 数据）都会重排该定时器。 */
  let closeWatchdog: ReturnType<typeof setTimeout> | null = null;
  const CLOSE_IDLE_TIMEOUT_MS = 30_000;

  /** 正在处理的 offer 数（保存对话框打开 / 文件接收中）。>0 时看门狗不得
   *  中止会话：多文件场景下下一个 ZFILE 可能在本文件的收尾（flushChain）
   *  期间就到达，若此时挂上定时器，用户停留在保存对话框超过 30s 就会被
   *  误判为"对端卡死"而把健康会话 CAN 掉。 */
  let offersInFlight = 0;

  function noteActivity() {
    lastActivityAt = Date.now();
    if (closeWatchdog) {
      clearTimeout(closeWatchdog);
      closeWatchdog = null;
    }
  }

  function armCloseWatchdog(sess: ZmodemSession) {
    // 会话已结束（session_end 已把 active 置 false）时不要挂看门狗：
    // 多文件场景下最后一个文件的 accept 与 session_end 几乎同时发生，
    // 此时再挂定时器会在 30 秒后往 shell 提示符里注入 CAN/BS 字节。
    // 还有在途 offer（对话框/接收中）时同样不挂——它的完成路径会再挂。
    if (sess.aborted() || !active.value || offersInFlight > 0) return;
    if (closeWatchdog) clearTimeout(closeWatchdog);
    closeWatchdog = setTimeout(() => {
      closeWatchdog = null;
      // 定时器触发时再次确认会话仍然存活、且没有在途 offer。
      // abort 自带 5×CAN+5×BS 并触发 session_end 复位状态；强化 CAN 序列
      // 确保远端退出。先进入静默排空，吞掉在途的协议字节。
      if (sess.aborted() || !active.value || offersInFlight > 0) return;
      startDiscard();
      sendHardAbort();
      sess.abort();
    }, CLOSE_IDLE_TIMEOUT_MS);
  }

  // store 在传输回调运行时获取（pinia 此时已激活；避免模块顶层依赖）。
  const transfer = useTransferStore();

  // --- 多文件下载：会话级保存目录 --------------------------------------------
  // 远端 `sz a b c` 会逐个文件报价（ZFILE 里的 files_remaining 含当前文件数）。
  // 没有默认下载目录时，旧实现每个文件弹一次另存为对话框（点多次）；多文件
  // 会话改为只在第一帧问一次目录，后续文件自动避让重名落盘，单文件仍走
  // 原生的另存为对话框（文件名可改）。
  /**
   * 批量下载的收尾方式：
   * - `counted`：已达到首帧声明的文件数；
   * - `ended`：会话协议正常收尾（ZFIN/OO）；
   * - `aborted`：会话被中止（取消 / 失败 / 对端中止 / 连接断开）。
   */
  type BatchOutcome = "counted" | "ended" | "aborted";

  /** 本次会话是否多文件（首帧 files_remaining > 1，或同一会话出现第二个报价）。 */
  let multiFile = false;
  /** 本次会话已收到的文件报价数（files_remaining 缺失时的多文件判定兜底）。 */
  let sessionOfferCount = 0;
  /** 本次批量下载的文件总数（首帧 files_remaining，含当前文件）；0 = 未知。 */
  let batchExpected = 0;
  /** 已成功落盘的文件数。 */
  let batchDoneCount = 0;
  /** 批量完成提示是否已展示（避免多文件收尾重复弹）。 */
  let batchSummaryShown = false;
  /**
   * session_end 到来时仍有文件在收尾（刷盘 / 关句柄未完成）：汇总提示先挂起，
   * 等最后一个 offer 处理完再出——最后一个文件的成功数是在刷盘之后才累加的，
   * 立刻汇总会把它漏掉（声明了总数时还会误报「成功 N-1 / 共 N」）。
   */
  let batchSummaryPending: BatchOutcome | null = null;
  /** 本次批量下载选择的目录；null 表示尚未选择或用户取消。 */
  let batchSaveDir: string | null = null;
  /** 是否已尝试过目录选择（取消后不再逐文件重弹）。 */
  let batchDirPrompted = false;
  /** 用户在目录选择里取消：整个会话应终止，而不是逐文件 skip。 */
  let batchCancelled = false;
  /** 默认下载目录失效的提示是否已展示（批量时只提示一次）。 */
  let missingDirWarned = false;

  function resetBatchState() {
    multiFile = false;
    sessionOfferCount = 0;
    batchExpected = 0;
    batchDoneCount = 0;
    batchSummaryShown = false;
    batchSummaryPending = null;
    batchSaveDir = null;
    batchDirPrompted = false;
    batchCancelled = false;
    missingDirWarned = false;
  }

  /**
   * 解析保存路径：
   * - 设置了默认下载目录且目录仍存在 → 直接自动命名落盘（零点击）；
   * - 多文件会话（ZFILE 的 files_remaining > 1）→ 只选一次目录，后续自动命名；
   * - 单文件 → 另存为对话框（可改名）。
   * 用户取消返回 null；目录选择取消时置 batchCancelled，由调用方终止会话。
   */
  async function resolveSavePath(
    name: string,
    filesRemaining?: number | null,
  ): Promise<string | null> {
    // MCP 发起的下载：保存路径由请求指定（不弹框、不改名，同名文件覆盖）。
    if (mcp) return mcp.localPath;
    // lrzsz 的 files_remaining 含当前文件：>1 说明后面还有文件，标记多文件
    // 会话（与保存方式无关：默认目录/批量目录下逐文件 success 也改为汇总）。
    if (!multiFile && typeof filesRemaining === "number" && filesRemaining > 1) {
      multiFile = true;
      batchExpected = filesRemaining;
    }
    const dir = await usableDownloadDir();
    if (dir) return uniquePathIn(dir, name);
    const configured = configuredDownloadDir();
    if (configured && !missingDirWarned) {
      missingDirWarned = true;
      ElMessage.warning(
        `默认下载目录不存在，已改用${multiFile ? "目录选择" : "另存为对话框"}：${configured}`,
      );
    }
    if (multiFile) {
      if (!batchDirPrompted) {
        batchDirPrompted = true;
        batchSaveDir = await zmodemPickFolder(
          batchExpected > 0
            ? `选择保存目录（本次共 ${batchExpected} 个文件）`
            : "选择保存目录（其余文件保存到此处）",
        ).catch(() => null);
        if (!batchSaveDir) {
          batchCancelled = true;
          return null;
        }
      }
      return batchSaveDir ? uniquePathIn(batchSaveDir, name) : null;
    }
    return zmodemSaveFile("保存文件（ZMODEM 下载）", name).catch(() => null);
  }

  /**
   * 批量下载的汇总提示（替代逐文件 success 弹窗）。
   *
   * 已达到首帧声明的文件数，或会话正常收尾 → "完成"；会话被中止且未达到声明数
   * → "已结束" / "已中止"。声明数未知（发送端不带 files_remaining）时无法靠
   * 计数判定完成，只能看会话是否正常收尾——中止的批次不能再报"完成"。
   * 一个都没成功时不提示（逐文件的失败 / 取消提示已经给过）。
   */
  function showBatchSummary(outcome: BatchOutcome) {
    if (!multiFile || batchSummaryShown || batchDoneCount === 0) return;
    // 还有文件在收尾：等它处理完（成功数已累加）再出，见 flushPendingBatchSummary。
    if (offersInFlight > 0) {
      batchSummaryPending = outcome;
      return;
    }
    batchSummaryShown = true;
    const complete =
      outcome !== "aborted" || (batchExpected > 0 && batchDoneCount >= batchExpected);
    if (complete) {
      ElMessage.success(`批量下载完成：共 ${batchDoneCount} 个文件`);
    } else if (batchExpected > 0) {
      ElMessage.warning(`批量下载已结束：成功 ${batchDoneCount} / 共 ${batchExpected} 个文件`);
    } else {
      ElMessage.warning(`批量下载已中止：已成功 ${batchDoneCount} 个文件`);
    }
  }

  /** 每个文件成功后调用：达到首帧声明的文件数时立即汇总，不等会话收尾。 */
  function maybeShowBatchSummary() {
    if (batchExpected > 0 && batchDoneCount >= batchExpected) showBatchSummary("counted");
  }

  /** 最后一个在途 offer 处理完时调用：会话已结束则补出挂起的汇总提示。 */
  function flushPendingBatchSummary() {
    if (offersInFlight > 0 || !batchSummaryPending) return;
    const outcome = batchSummaryPending;
    batchSummaryPending = null;
    showBatchSummary(outcome);
  }

  async function runReceive(sess: ZmodemSession) {
    sess.on("offer", (offer: ZmodemOffer) => {
      noteActivity();
      void receiveOffer(sess, offer);
    });
    // 发送 ZRINIT，远端收到后开始 ZFILE 报价。
    await sess.start();
  }

  /**
   * 处理一个文件报价。
   *
   * 外层只负责"在途 offer 计数 + 收尾看门狗"：一个 offer 处理完（成功 /
   * 用户取消 / 失败）后挂看门狗，若此时还有别的 offer 在途（多文件连续
   * 到达），armCloseWatchdog 会自行跳过，等最后一个处理完再挂。
   */
  async function receiveOffer(sess: ZmodemSession, offer: ZmodemOffer) {
    offersInFlight++;
    try {
      await receiveOfferInner(sess, offer);
    } finally {
      offersInFlight--;
      if (!sess.aborted()) armCloseWatchdog(sess);
      // 会话已结束（最后一个文件刷盘期间收到 ZFIN/OO）：现在成功数已定，补出汇总。
      flushPendingBatchSummary();
      // MCP 传输走到这里还没报过结果：报价处理提前退出，按未完成报。
      finishMcp(false, "传输未完成");
    }
  }

  async function receiveOfferInner(sess: ZmodemSession, offer: ZmodemOffer) {
    const details = offer.get_details();
    const name = (details.name || "unnamed").split(/[\\/]/).pop() || "unnamed";

    // 兜底：发送端不带 files_remaining（或口径为"本文件之后还剩几个"）时，
    // 同一会话出现第二个报价即判定为多文件，此后不再逐文件弹另存为。
    sessionOfferCount++;
    if (sessionOfferCount > 1) multiFile = true;

    // MCP 传输只传一个文件：远端在一个会话里报出第二个文件，说明传的不是预期
    // 的那个，立即中止，不让它再覆盖本地文件。
    if (mcp && sessionOfferCount > 1) {
      finishMcp(false, "远端在一个会话里发送了多个文件，MCP 传输只支持单个文件");
      startDiscard();
      sendHardAbort();
      sess.abort();
      return;
    }

    // 对话框命令异常（后端错误）按取消处理，避免走"传输异常"误报路径。
    const path = await resolveSavePath(name, details.files_remaining).catch(() => null);
    // 对话框打开期间会话已被重置/中止（连接断开、页签关闭）：不再响应该报价，
    // 否则用户选完路径后仍会落盘，并对已中止的会话调 accept/skip。
    if (session !== sess) return;
    if (!path) {
      if (batchCancelled) {
        // 多文件时在目录选择里取消：终止整个会话（别让远端继续逐个报价、
        // 也别逐文件 skip 拖 5 秒）。发生在首个 ZFILE 报价、尚未发 ZRPOS，
        // 远端没有文件数据在发，不需要静默排空（避免把随后出现的 shell
        // 提示符一并吞掉）；协议头由 writeTerminalBytes 剥离。
        ElMessage.warning("已取消批量下载");
        sendHardAbort();
        sess.abort();
        return;
      }
      // 用户取消：跳过该文件（ZSKIP），远端继续下一个或结束会话。
      //
      // 注意：Receive 会话没有 close() 方法（只有 Send 有），不能像上传那样
      // 调 sess.close()——那会同步抛 TypeError，被 catch 吞掉后立刻走硬中止，
      // 把 `sz a.txt b.txt` 的后续文件全部截断。
      // 正确做法是只 skip：远端要么发下一个 ZFILE（offer 事件），要么发
      // ZFIN 结束（库自动回 ZFIN 并触发 session_end）。两者都不来说明对端
      // 已卡死，等待窗口内无任何活动则强制中止（否则键盘被永久门控）。
      offer.skip();
      const before = lastActivityAt;
      // 5 秒内没有任何活动（无新 offer、无 session_end、无数据）才判定对端
      // 卡死。窗口不能太短：ZSKIP 之后远端是否立刻发下一个 ZFILE 取决于
      // 网络往返与远端读文件速度，过早硬中止会把后续文件全部截断。
      await new Promise<void>((r) => setTimeout(r, 5000));
      if (!sess.aborted() && lastActivityAt === before) {
        startDiscard();
        sendHardAbort();
        sess.abort();
      }
      return;
    }

    // 创建本地文件失败（目录只读/文件名含非法字符等）时必须中止会话：
    // offer 未 accept/skip 的话远端 sz 挂起、不会产生 session_end，
    // active 永久为 true，终端键盘被门控（只能断开重连）。
    // MCP 下载的保存路径由调用方指定、可能已有同名文件：数据先写到目标旁的
    // 临时文件，整份收完再改名到位（见函数末尾）。目标位置原有的文件在整个
    // 过程中原封不动——中途失败 / 取消只是删掉临时文件。交互流程的保存路径不会
    // 指向已有文件（默认目录自动避让、另存为对话框由用户确认），不需要暂存。
    const writePath = mcp ? `${path}.xterm-part` : path;
    let handle: Awaited<ReturnType<typeof create>>;
    try {
      handle = await create(writePath);
    } catch (e) {
      finishMcp(false, `无法创建本地文件 ${path}（${String(e)}）`);
      ElMessage.error(`下载失败：无法创建文件 ${path}（${String(e)}）`);
      startDiscard();
      sendHardAbort();
      sess.abort();
      return;
    }
    progress.value = {
      kind: "download",
      name,
      transferred: 0,
      total: details.size ?? 0,
    };

    // 下载列表记录（框架顶部呼出）：进度随 on_input 更新，结束按结果落状态。
    const taskId = `zmodem-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
    transfer.add({
      id: taskId,
      name,
      direction: "download",
      transferred: 0,
      total: details.size ?? 0,
      status: "running",
      source: "zmodem",
      localPath: path,
    });

    // 攒批落盘：input 回调只压缓冲，flush 链串行写文件（避免并发写交错）。
    // 注意 flush 链不吞错：写盘失败让 rejection 传播到 await flushChain，
    // 由 catch 提示"下载失败"，避免磁盘满/权限错误时误报"已下载"。
    let buffer: Uint8Array[] = [];
    let buffered = 0;
    let flushChain: Promise<unknown> = Promise.resolve();
    const flush = () => {
      if (!buffer.length) return;
      const all = new Uint8Array(buffered);
      let off = 0;
      for (const chunk of buffer) {
        all.set(chunk, off);
        off += chunk.length;
      }
      buffer = [];
      buffered = 0;
      flushChain = flushChain.then(() => handle.write(all));
    };

    // 会话结束（连接断开/取消/对端中止）时立即结束 accept：zmodem.js 的
    // accept promise 只在收到 ZEOF 时才 settle，不兜底会永久挂起、句柄不关。
    const sessionEnded = new Promise<void>((resolve) => {
      sess.on("session_end", () => {
        resolve();
      });
    });

    // 60 秒无数据视为远端挂死，主动中止（正常传输中 on_input 持续刷新计时）。
    let timedOut = false;
    let inactivityTimer: ReturnType<typeof setTimeout> | null = null;
    const refreshTimer = () => {
      if (inactivityTimer) clearTimeout(inactivityTimer);
      inactivityTimer = setTimeout(() => {
        timedOut = true;
        if (!sess.aborted()) sess.abort();
      }, 60_000);
    };

    // MCP 下载：数据是否已完整收进临时文件（改名到位后才算成功，见函数末尾）。
    let completed = false;
    let received: number | undefined;
    try {
      await Promise.race([
        offer.accept({
          on_input: (octets) => {
            refreshTimer();
            noteActivity();
            const chunk = new Uint8Array(octets);
            buffer.push(chunk);
            buffered += chunk.length;
            if (progress.value) progress.value.transferred += chunk.length;
            transfer.update(taskId, { transferred: progress.value?.transferred ?? 0 });
            if (buffered >= FLUSH_THRESHOLD) flush();
          },
        }),
        sessionEnded,
      ]);
      // ZEOF 后还有最后一批缓冲未刷盘。
      flush();
      await flushChain;
      if (timedOut) {
        transfer.update(taskId, {
          status: "error",
          message: "远端 60 秒无数据，已中止",
          endedAt: Date.now(),
        });
        ElMessage.error(`下载失败：${name}（远端 60 秒无数据，已中止）`);
        finishMcp(false, "远端 60 秒无数据，传输已中止");
      } else if (sess.aborted()) {
        transfer.update(taskId, { status: "cancelled", endedAt: Date.now() });
        ElMessage.warning(`下载已中止：${name}`);
        finishMcp(false, "传输被中止");
      } else if (mcp) {
        received = details.size ?? progress.value?.transferred;
        completed = true;
      } else {
        transfer.update(taskId, { status: "done", endedAt: Date.now() });
        // 成功数对整个会话累计（含多文件判定成立之前完成的文件）。
        batchDoneCount++;
        // 批量下载：逐文件 success 弹窗会刷屏，改为全部完成后汇总一条。
        if (multiFile) maybeShowBatchSummary();
        else ElMessage.success(`已下载：${name}`);
      }
      // ZFIN 收尾是协议**自动完成**的：远端 sz 发完文件后发 ZFIN，
      // zmodem.js 的 Receive 会话会自动回 ZFIN、收到 OO 后触发 session_end
      // 并把 active 复位。Receive 会话没有 close() 方法（只有 Send 有），
      // 绝不能在这里调 sess.close()。
      // 收尾看门狗由 receiveOffer 的外层 finally 统一挂（那里还负责
      // offersInFlight 计数，避免把"用户停留在保存对话框"误判为卡死）。
    } catch (err) {
      if (!sess.aborted()) {
        console.warn("[zmodem] 下载失败", err);
        finishMcp(false, err instanceof Error ? err.message : String(err));
        transfer.update(taskId, {
          status: "error",
          message: err instanceof Error ? err.message : String(err),
          endedAt: Date.now(),
        });
        ElMessage.error(`下载失败：${err instanceof Error ? err.message : String(err)}`);
        // 失败同样必须中止会话：否则 session_end 不触发，active 永久为 true
        // 把键盘/粘贴全部吞掉，而进度浮层（含取消按钮）已在 finally 里消失，
        // 用户只能断开重连才能恢复输入。与上传路径的 catch 保持一致。
        startDiscard();
        sendHardAbort();
        sess.abort();
      } else {
        transfer.update(taskId, { status: "cancelled", endedAt: Date.now() });
        finishMcp(false, "传输被中止");
      }
    } finally {
      if (inactivityTimer) clearTimeout(inactivityTimer);
      progress.value = null;
      await handle.close().catch(() => {});
    }

    if (!mcp) return;
    // MCP 下载的收尾（句柄已关，Windows 上才能改名 / 删除）：临时文件改名到位，
    // 或者删掉它。目标位置原有的文件只在整份数据收齐之后才被替换。
    if (!completed) {
      await remove(writePath).catch(() => {});
      return;
    }
    try {
      await rename(writePath, path);
    } catch (e) {
      await remove(writePath).catch(() => {});
      transfer.update(taskId, { status: "error", endedAt: Date.now() });
      ElMessage.error(`下载失败：无法把文件放到 ${path}（${String(e)}）`);
      finishMcp(false, `无法把文件放到 ${path}（${String(e)}）`);
      return;
    }
    transfer.update(taskId, { status: "done", endedAt: Date.now() });
    ElMessage.success(`MCP 下载完成：${name}`);
    finishMcp(true, "下载成功", received, path);
  }

  // ---------------------------------------------------------------------------
  // 上传：远端 rz ← 我们
  // ---------------------------------------------------------------------------

  async function runSend(sess: ZmodemSession) {
    // MCP 发起的上传：文件由请求指定，不弹选择框。
    const paths = mcp
      ? [mcp.localPath]
      : // 对话框命令异常（后端错误）按取消处理，避免走"传输异常"误报路径。
        await zmodemPickFiles("选择要上传的文件（ZMODEM）").catch(() => [] as string[]);
    if (!paths || paths.length === 0) {
      // 用户取消：中止会话（发送 5×CAN+5×BS）并补发强化中止序列，确保
      // 远端 rz 退出、终端回到 shell 提示符；进入检测抑制窗口防止远端残留
      // 的 ZRQINIT 重试帧再次弹框；静默排空吞掉取消瞬间的在途字节。
      suppressDetection();
      startDiscard();
      // reset()（如连接断开）可能已中止过会话：二次 abort 会抛 already_aborted。
      if (!sess.aborted()) sess.abort();
      sendHardAbort();
      return;
    }
    const list = Array.isArray(paths) ? paths : [paths];

    // 会话结束兜底：连接断开后 zmodem.js 的 send_offer promise 可能永不
    // settle，race 保证 runSend 能退出（退出后由 aborted 守卫逐层 return）。
    // sendEndedFired 标记用于完成路径判定 close() 后会话是否真的结束。
    let sendEndedFired = false;
    const sendEnded = new Promise<null>((resolve) => {
      sess.on("session_end", () => {
        sendEndedFired = true;
        resolve(null);
      });
    });

    // MCP 上传的结果依据：文件数据是否完整发完（在 ZFIN 握手之前就已成定论）。
    let sent = false;
    let sentBytes = 0;
    try {
      for (const p of list) {
        if (sess.aborted()) return;
        // MCP 上传按远端目标文件名报价：后端已先 cd 到目标目录，rz 存到当前目录。
        const name = mcp?.remoteName || p.split(/[\\/]/).pop() || "file";
        const info = await stat(p);
        progress.value = {
          kind: "upload",
          name,
          transferred: 0,
          total: info.size ?? 0,
        };

        const xfer = await Promise.race([
          sess.send_offer({
            name,
            size: info.size ?? 0,
            mode: 0o644,
            mtime: info.mtime ? Math.floor(info.mtime.getTime() / 1000) : undefined,
          }),
          sendEnded,
        ]);
        if (!xfer) continue; // 远端跳过该文件 / 会话已结束

        const handle = await openFile(p, { read: true });
        try {
          const chunk = new Uint8Array(READ_CHUNK);
          let transferred = 0;
          for (;;) {
            // 连接断开（sender 写失败已 abort）：立即停止读盘，避免把整个
            // 文件无意义地读完（drainWrites 因 sender 吞错会立即返回）。
            if (sess.aborted()) break;
            const n = await handle.read(chunk);
            if (n === null || n === 0) break;
            const slice = n === chunk.length ? chunk : chunk.slice(0, n);
            xfer.send(slice);
            transferred += n;
            if (progress.value) progress.value.transferred = transferred;
            // 背压：等这一块全部写入 SSH 通道（含确认）再读下一块。
            await drainWrites();
          }
          await xfer.end();
          sent = true;
          sentBytes = transferred;
        } finally {
          await handle.close().catch(() => {});
        }
      }
      if (!sess.aborted()) {
        if (mcp) {
          // 文件数据已发完即成功（ZFIN 握手在下面进行）；一个文件都没发成说明
          // 远端拒绝了报价，不能报成功。
          finishMcp(
            sent,
            sent ? "上传成功" : "远端拒绝接收文件",
            sent ? sentBytes : undefined,
          );
        }
        // ZFIN 收尾握手，远端无响应时 15s 超时兜底，避免挂起。
        await withTimeout(sess.close(), 15_000);
        ElMessage.success(mcp ? "MCP 上传完成" : "上传完成");
        // close 超时/对端未回 ZFIN：与下载路径对称的强制收尾，防止 active
        // 卡 true（键盘被门控）、远端 rz 不退出。
        if (!sendEndedFired && !sess.aborted()) {
          sendHardAbort();
          sess.abort();
        }
      }
    } catch (err) {
      if (!sess.aborted()) {
        console.warn("[zmodem] 上传失败", err);
        finishMcp(false, err instanceof Error ? err.message : String(err));
        ElMessage.error(`上传失败：${err instanceof Error ? err.message : String(err)}`);
        // abort() 二次调用会抛 already_aborted，先判 aborted 状态。
        sess.abort();
      }
    }
    // MCP 上传走到这里还没报过结果（会话中途被中止、本地文件读不了等）：按未完成报。
    finishMcp(false, "上传未完成");
  }

  // ---------------------------------------------------------------------------
  // Sentry / 生命周期
  // ---------------------------------------------------------------------------

  /** 暂扣的终端输出尾部：可能是被数据块边界截断的 ZMODEM HEX 头。 */
  let terminalCarry: number[] = [];

  /**
   * 把 Sentry 放行的非协议字节写终端（剥掉 ZMODEM HEX 头残留）。
   *
   * zmodem.js 会把触发会话的初始头原样转发给终端；上传/下载结束后提示符
   * 回车覆盖行首时，行尾就留下协议头碎片。这里整段剥离（含跨块拆分的头），
   * 并对尾部可能是半截头的数据暂扣到下一块，避免残片提前写进终端。
   */
  function writeTerminalBytes(octets: number[]) {
    // 快速路径：无暂扣且不含 ZDLE。ZMODEM 头必然含 0x18，可直接透传。
    if (!terminalCarry.length && octets.indexOf(0x18) === -1) {
      writeOutput(new Uint8Array(octets));
      return;
    }
    const data = terminalCarry.length ? terminalCarry.concat(octets) : octets;
    terminalCarry = [];
    const out: number[] = [];
    let i = 0;
    while (i < data.length) {
      if (data[i] === 0x2a) {
        if (isHexHeaderAt(data, i)) {
          i += ZMODEM_HEX_HEADER_LEN;
          // HEX 头固定以 CR/LF 收尾（lrzsz 用 0x8a）：属于协议框架，
          // 一并剥掉，避免终端多出一个空行。
          if (i < data.length && data[i] === 0x0d) i++;
          if (i < data.length && (data[i] === 0x0a || data[i] === 0x8a)) i++;
          continue;
        }
        if (isHexHeaderPrefixAt(data, i)) {
          terminalCarry = data.slice(i);
          break;
        }
      }
      out.push(data[i++]);
    }
    if (out.length) writeOutput(new Uint8Array(out));
  }

  /** 擦除 ZMODEM 触发行（如 "rz waiting to receive.**B..."）。
   *
   * 直接写控制序列，绕过输出编码解码器，避免打断 GBK 等流式解码状态。 */
  function clearTriggerLine() {
    getTerm()?.write("\r\x1b[2K");
  }

  function handleDetect(detection: ZmodemDetection) {
    // 防御：会话进行中，或刚取消过传输（远端残留起始帧重试）时拒绝新检测。
    if (active.value || Date.now() < suppressUntil) {
      detection.deny();
      return;
    }
    const sess = detection.confirm();
    // 新会话：重置多文件下载的目录选择/计数状态。
    resetBatchState();
    // 擦掉触发行：同步清一次清掉此前分块透传的触发文本（远端 rz 的
    // "rz waiting to receive."）；微任务再清一次——Sentry 在 on_detect
    // 返回后才把本数据块写终端，残尾此时才落到行上。
    clearTriggerLine();
    queueMicrotask(clearTriggerLine);
    session = sess;
    active.value = true;
    // session_end 在 abort() 里同样会触发，且此时 sess.aborted() 已置位——据此
    // 区分「被中止」与「协议正常收尾」（批量下载的收尾提示需要）。
    sess.on("session_end", () => onSessionEnd(sess.aborted()));
    // 每个会话重新认领：上一个会话的 MCP 请求不能带进这一个。
    mcp = null;
    mcpReported = false;
    void (async () => {
      try {
        // SSH MCP「终端标签页绑定」发起的传输：向后端认领登记的请求，路径按它来。
        // 远端 sz（本机接收）是下载，远端 rz（本机发送）是上传。
        if (getInstanceId()) {
          mcp = await mcpZmodemTake(
            getInstanceId(),
            sess.type === "receive" ? "download" : "upload",
          ).catch(() => null);
          // 等待期间会话已被中止（连接断开 / 协议异常）：不再往下走。请求已经认领
          // 的话必须给出结果，否则后端会一直等到整体超时。
          if (session !== sess) {
            finishMcp(false, "会话在开始前已结束");
            return;
          }
          if (mcp) void mcpZmodemReport(mcp.requestId).catch(() => {});
        }
        if (sess.type === "receive") {
          await runReceive(sess);
        } else {
          await runSend(sess);
        }
      } catch (err) {
        console.warn("[zmodem] 会话异常", err);
        if (!sess.aborted()) {
          ElMessage.error(`传输异常：${err instanceof Error ? err.message : String(err)}`);
          sess.abort();
        }
      }
    })();
  }

  /** 初始化 Sentry（须在终端数据监听器注册之前调用）。 */
  function init() {
    sentry = new Zmodem.Sentry({
      to_terminal: (octets) => {
        writeTerminalBytes(octets);
      },
      sender,
      on_detect: handleDetect,
      on_retract: () => {
        /* 误检测自动回退，无需处理 */
      },
    });
  }

  /** 喂入远端输出字节（终端数据监听器调用）。
   *  取消后的静默排空窗口内直接丢弃（否则远端残留协议字节刷成乱码）。
   *
   *  性能：Sentry.consume 会把 Uint8Array 逐字节装箱成普通数组并全量线性扫描
   *  （zmodem.js 内部实现），高吞吐输出（cat 大文件 / 编译日志）会把主线程
   *  钉死。ZMODEM 起始序列（`**\x18B0`）恒含 ZDLE（0x18）：不含 0x18 的批次
   *  不可能推进检测，直接绕过 Sentry 写终端（扣住尾部 "*" 前缀防起始序列
   *  跨批拆断漏检）；含 0x18 时分块 consume（防 push.apply 触发实参上限
   *  RangeError 导致整批输出丢失）。会话进行中协议数据可能完全不含 0x18
   *  （无转义字节的文件内容），必须无条件走 Sentry。 */
  function feed(bytes: Uint8Array) {
    if (!sentry) return;
    if (shouldDiscard()) return;
    try {
      if (active.value || session) {
        consumeChunked(bytes);
        return;
      }
      const merged = bypassCarry.length ? concatBytes(bypassCarry, bytes) : bytes;
      bypassCarry = new Uint8Array(0);
      // 暂扣已并入 merged：作废待冲刷定时器（hold 命中时下面重新排程）。
      if (carryFlushTimer) {
        clearTimeout(carryFlushTimer);
        carryFlushTimer = null;
      }
      // 上一块尾部暂扣着半截协议头时不能走旁路：续块不含 ZDLE，但只有喂给
      // Sentry 才能拼出完整起始序列完成检测（暂扣也会一并判定/剥除）。
      if (merged.indexOf(0x18) === -1 && !terminalCarry.length) {
        // 不可能含 ZMODEM 起始序列：直写终端，扣住尾部 "*" 前缀。
        const hold = trailingStartPrefixLen(merged);
        if (hold > 0) {
          bypassCarry = merged.slice(merged.length - hold);
          writeOutput(merged.subarray(0, merged.length - hold));
          // 起始序列是连续突发：静默超过 CARRY_FLUSH_MS 即按普通输出补写，
          // 否则行尾 "*" 会一直不可见（要等下一个字节到达才并入输出）。
          carryFlushTimer = setTimeout(flushCarry, CARRY_FLUSH_MS);
        } else {
          writeOutput(merged);
        }
        return;
      }
      consumeChunked(merged);
    } catch (err) {
      // 协议异常（对方中止 / 收尾帧不符预期 / 偏移不匹配）会从 consume 抛出。
      // 会话还活着时抛错，说明 zmodem.js 状态机已不可恢复：只记日志的话
      // active 会一直为 true（键盘被门控），Sentry 还会把后续输出继续喂给
      // 坏掉的会话——终端冻结到 30s 收尾看门狗 / 60s 无数据超时才恢复。
      console.warn("[zmodem] consume 异常", err);
      // 例外：「未处理的头」不改会话状态，可恢复（见 isUnhandledHeaderError）。
      if (isUnhandledHeaderError(err)) return;
      abortBrokenSession(err);
    }
  }

  /** consume 抛出协议异常且会话尚未结束时调用：立即中止，恢复输出透传。
   *  `reason` 带进提示：zmodem.js 的异常多为裸字符串（非 Error），部分还把
   *  整个输入缓冲拼进消息，截断后再展示。 */
  function abortBrokenSession(reason: unknown) {
    if (!active.value || !session || session.aborted()) return;
    startDiscard();
    sendHardAbort();
    session.abort();
    const detail = reason instanceof Error ? reason.message : String(reason);
    const shown = detail.length > 120 ? `${detail.slice(0, 120)}…` : detail;
    ElMessage.error(`ZMODEM 会话异常，已中止传输：${shown}`);
  }

  /**
   * zmodem.js 收到「当前状态没有处理器」的头时抛的错误（"Unhandled header: X"）。
   *
   * 这类错误是**可恢复**的：抛出前不改任何会话状态（在等的应答照常处理）。
   * 典型来源是 lrzsz 的 rz：收到报价前它按超时周期重发 ZRINIT（zmodem.js 源码
   * 注释：初次之后还会再发 4 次），文件选择框多开一会儿就会遇到——若据此中止
   * 会话，选文件稍慢的上传会被无声掐断。不能按「状态机已坏」处理。
   */
  function isUnhandledHeaderError(err: unknown): boolean {
    const msg = err instanceof Error ? err.message : String(err);
    return msg.includes("Unhandled header:");
  }

  /** 分块喂 Sentry 的块大小：zsentry 内部 `cache.push.apply(cache, array_like)`
   *  展开整块入参，块超过 JS 引擎实参上限（约 65535）会抛 RangeError，
   *  而外层 catch 会吞掉——表现为整批输出静默丢失。 */
  const CONSUME_CHUNK = 16 * 1024;

  function consumeChunked(bytes: Uint8Array) {
    if (!sentry) return;
    for (let i = 0; i < bytes.length; i += CONSUME_CHUNK) {
      sentry.consume(bytes.subarray(i, Math.min(i + CONSUME_CHUNK, bytes.length)));
    }
  }

  /** 绕过 Sentry 直写时暂扣的尾部前缀：可能是 ZMODEM 起始序列开头（"*"|"**"）
   *  的最长后缀长度（0/1/2），与下一批拼接后再判定，防止起始序列跨批拆断。 */
  let bypassCarry = new Uint8Array(0);

  /** 暂扣的冲刷定时器：暂扣只是"可能起头 ZMODEM 起始序列"的临时保留，
   *  没有超时兜底的话行尾 "*"（如用户键入 `*` 的回显）会一直扣着不显示，
   *  要等下一个字节到达并入后才写出——表现为"敲 `*` 要再按一个键才出现"。 */
  let carryFlushTimer: ReturnType<typeof setTimeout> | null = null;

  /** 清理定时器并补写暂扣字节（定时器到期时调用）。 */
  function flushCarry() {
    carryFlushTimer = null;
    if (!bypassCarry.length) return;
    const pending = bypassCarry;
    bypassCarry = new Uint8Array(0);
    writeOutput(pending);
  }

  function trailingStartPrefixLen(bytes: Uint8Array): number {
    const n = bytes.length;
    if (n >= 1 && bytes[n - 1] === 0x2a) {
      return n >= 2 && bytes[n - 2] === 0x2a ? 2 : 1;
    }
    return 0;
  }

  function concatBytes(a: Uint8Array, b: Uint8Array): Uint8Array {
    const out = new Uint8Array(a.length + b.length);
    out.set(a);
    out.set(b, a.length);
    return out;
  }

  /** 取消当前传输（进度浮层的"取消"按钮）：中止会话 + 补发强化中止序列，
   *  并进入静默排空——远端 sz/rz 收到取消到真正停发之间的在途协议字节
   *  直接丢弃，不透传成乱码。 */
  function cancel() {
    if (session && !session.aborted()) {
      startDiscard();
      session.abort();
      sendHardAbort();
    }
  }

  /** 连接断开/重绑等场景的强制复位：先中止会话让 zmodem.js 状态机退出，
   *  再清引用。同时终止静默排空窗口——否则窗口内新会话的 attach 快照与
   *  首批 live 事件会被 shouldDiscard 整段吞掉，新会话首屏空白。 */
  function reset() {
    // MCP 传输随连接一起结束。
    finishMcp(false, "终端连接已断开");
    // 批量下载状态属于旧会话（可能停在目录对话框上）：须先于 abort 复位——
    // abort 会同步触发 session_end（汇总提示），先复位才不会弹旧批次的收尾提示。
    resetBatchState();
    if (session && !session.aborted()) session.abort();
    if (discardGapTimer) clearTimeout(discardGapTimer);
    discardGapTimer = null;
    discarding = false;
    // 丢弃 ≤2 字节的待冲刷暂扣：其归属旧会话，写进重绑后的新画面是脏数据。
    if (carryFlushTimer) clearTimeout(carryFlushTimer);
    carryFlushTimer = null;
    bypassCarry = new Uint8Array(0);
    // 终端输出的半截协议头同样属于旧会话，丢弃（不能写进新连接画面）。
    terminalCarry = [];
    onSessionEnd();
  }

  return { active, progress, init, feed, cancel, reset };
}
