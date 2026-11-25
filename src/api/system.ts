// 系统集成（调用操作系统外壳）。
import { invoke } from "@tauri-apps/api/core";

/**
 * 在系统文件管理器中打开目标所在目录并选中它（Windows 为资源管理器）。
 *
 * 路径不存在时后端返回错误（提示文件可能已被移动/删除）。
 */
export function revealInFolder(path: string): Promise<void> {
  return invoke<void>("reveal_in_folder", { path });
}

/**
 * 用系统默认浏览器打开外部 URL。
 *
 * 前端所有可点击链接都必须走这里：Tauri webview 里 `<a href>` 的默认行为
 * 是在应用内导航（整个窗口被外部网页替换，未保存状态全丢）。后端只放行
 * http/https/mailto。
 */
export function openExternalUrl(url: string): Promise<void> {
  return invoke<void>("open_external_url", { url });
}

/**
 * 托盘图标当前是否存在（关闭到托盘是否可用于恢复窗口）。
 *
 * 隐藏窗口前先探测：托盘创建失败时退回普通关闭流程，避免窗口藏起来后
 * 无法再唤出。
 */
export function trayIsActive(): Promise<boolean> {
  return invoke<boolean>("tray_is_active");
}
