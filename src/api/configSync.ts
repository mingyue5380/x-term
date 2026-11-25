import { invoke } from "@tauri-apps/api/core";
import type { BackupCounts } from "./backup";
import type { ConfigSyncSettings } from "./types";

/** 同步配置视图（后端 config_sync_load 返回，不含机密明文）。 */
export interface ConfigSyncView {
  config: ConfigSyncSettings;
  hasToken: boolean;
  hasPassphrase: boolean;
  lastSyncAt: string | null;
}

/** 一次同步的结果摘要。 */
export interface SyncReport {
  /** 仅检查：未写本机数据、未提交。 */
  dryRun: boolean;
  /** 远端分支上已有配置文件。 */
  remoteExists: boolean;
  /** 远端有本机没见过的配置，已（dryRun 时：将会）合并进本机。 */
  pulled: boolean;
  /** 本机配置相对远端有变化，已（dryRun 时：将会）提交并推送。 */
  pushed: boolean;
  counts: BackupCounts;
  /** 远端配置最后由哪台设备同步。 */
  remoteDevice: string | null;
  /** 远端配置最后同步时间（RFC3339）。 */
  remoteTime: string | null;
}

export function configSyncLoad(): Promise<ConfigSyncView> {
  return invoke<ConfigSyncView>("config_sync_load");
}

/**
 * 保存同步配置。
 * @param token 访问令牌：undefined = 保持不变，空串 = 清除
 * @param passphrase 同步口令：undefined = 保持不变，空串 = 清除
 */
export function configSyncSave(
  config: ConfigSyncSettings,
  token?: string,
  passphrase?: string,
): Promise<ConfigSyncView> {
  return invoke<ConfigSyncView>("config_sync_save", { config, token, passphrase });
}

/** 执行一次同步（拉取 → 合并 → 提交 → 推送）。 */
export function configSyncRun(dryRun: boolean): Promise<SyncReport> {
  return invoke<SyncReport>("config_sync_run", { dryRun });
}

/** 断开同步：删除本地克隆与机密（不动远端仓库与本机数据）。 */
export function configSyncDisconnect(): Promise<void> {
  return invoke<void>("config_sync_disconnect");
}
