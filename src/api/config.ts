import { invoke } from "@tauri-apps/api/core";
import type { Settings } from "./types";

export function settingsLoad(): Promise<Settings> {
  return invoke<Settings>("settings_load");
}

/**
 * 保存设置，返回**落盘的合并结果**。
 *
 * 多开时后端会把"本次提交"与磁盘上的最新内容做三方合并（保留另一实例的
 * 修改），因此返回值可能不等于入参——调用方应把它回灌到 store，保持前后端
 * 基线一致（见 stores/settings.ts 的 applySettings）。
 */
export function settingsSave(settings: Settings): Promise<Settings> {
  return invoke<Settings>("settings_save", { settings });
}

/** 打开终端输出日志目录（系统文件管理器），返回目录路径。 */
export function openLogsDir(): Promise<string> {
  return invoke<string>("open_logs_dir");
}
