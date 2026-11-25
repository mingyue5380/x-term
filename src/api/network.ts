import { invoke } from "@tauri-apps/api/core";

// ---------------------------------------------------------------------------
// 端口扫描
// ---------------------------------------------------------------------------

export type ScanMode = "local" | "ssh";

export interface ScanParams {
  /** local = 本机 TCP connect 扫描；ssh = 经所选 SSH 会话扫描。 */
  mode: ScanMode;
  host: string;
  /** 端口表达式，如 "22,80,8000-8100"。 */
  ports: string;
  timeoutMs: number;
  concurrency: number;
  /** SSH 模式必填。 */
  sessionId: string | null;
}

export interface ScanResult {
  host: string;
  port: number;
  /** open | closed | filtered | error */
  state: string;
  latencyMs: number | null;
  detail: string | null;
}

export interface ScanProgressEvent {
  scanId: string;
  completed: number;
  total: number;
  open: number;
}

export interface ScanResultEvent {
  scanId: string;
  result: ScanResult;
}

export interface ScanDoneEvent {
  scanId: string;
  results: ScanResult[];
  cancelled: boolean;
  error: string | null;
}

/** 启动扫描（立即返回，进度/结果走 network:scan_* 事件）。 */
export function networkScanStart(params: ScanParams, scanId: string): Promise<void> {
  return invoke<void>("network_scan_start", { params, scanId });
}

export function networkScanCancel(scanId: string): Promise<void> {
  return invoke<void>("network_scan_cancel", { scanId });
}

// ---------------------------------------------------------------------------
// 远程抓包
// ---------------------------------------------------------------------------

export interface CaptureParams {
  sessionId: string;
  /** tcpdump 网卡，如 any / eth0。 */
  interface: string;
  /** BPF 过滤表达式，可空。 */
  filter: string;
  /** 0 = 不限。 */
  maxPackets: number;
  useSudo: boolean;
  /** 仅本次使用，不落盘；空/null 时使用 sudo -n。 */
  sudoPassword: string | null;
  /** 本地 pcap 保存路径（save 对话框选择）。 */
  localPath: string;
}

export interface CapturePacketsEvent {
  captureId: string;
  packets: string[];
  totalPackets: number;
  bytes: number;
}

export type CaptureState = "running" | "stopped" | "done" | "error";

export interface CaptureStateEvent {
  captureId: string;
  state: CaptureState;
  packets: number;
  bytes: number;
  path: string;
  message: string | null;
}

export interface CaptureLogEvent {
  captureId: string;
  line: string;
}

/** 启动抓包（立即返回；会先创建/截断本地 pcap 文件）。 */
export function networkCaptureStart(
  params: CaptureParams,
  captureId: string,
): Promise<void> {
  return invoke<void>("network_capture_start", { params, captureId });
}

export function networkCaptureStop(captureId: string): Promise<void> {
  return invoke<void>("network_capture_stop", { captureId });
}
