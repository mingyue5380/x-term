import { invoke } from "@tauri-apps/api/core";
import type { FileEntry, FileMeta } from "./types";

/** 文件后端协议。 */
export type FileBackendKind = "s3" | "ftp" | "ftps" | "smb" | "nfs";

/** 协议级可选项（后端 FileAccountOptions）；各协议只使用相关字段。 */
export interface FileAccountOptions {
  /** FTPS：true=隐式（默认 990），false=显式 AUTH TLS（默认 21）。 */
  implicitTls: boolean;
  /** FTPS：接受无效/自签名服务器证书。 */
  acceptInvalidCerts: boolean;
  /** SMB：域（空=本地/工作组）。 */
  domain: string;
  /** NFS：协议版本 "3" | "4.0" | "4.1" | "4.2"。 */
  nfsVersion: string;
  /** NFS：AUTH_SYS UID（null=系统默认；Windows 为 65534）。 */
  uid: number | null;
  /** NFS：AUTH_SYS GID。 */
  gid: number | null;
  /** NFS：使用非特权源端口（export 配置 insecure 时勾选）。 */
  noresvport: boolean;
  /** NFS：MOUNT 协议端口（null=portmapper 发现）。 */
  mountPort: number | null;
}

export function defaultFileAccountOptions(): FileAccountOptions {
  return {
    implicitTls: false,
    acceptInvalidCerts: false,
    domain: "",
    nfsVersion: "3",
    uid: null,
    gid: null,
    noresvport: false,
    mountPort: null,
  };
}

/**
 * 文件后端账号（对应后端 FileAccount）。
 *
 * `bucket` 按协议复用：S3 bucket / SMB 共享名 / NFS 导出路径；
 * FTP/FTPS 不使用。`basePath` 为 FTP 初始目录或 SMB/NFS 起始子目录。
 */
export interface FileAccount {
  id: string;
  name: string;
  kind: FileBackendKind;
  endpoint: string;
  region: string;
  bucket: string;
  credentialId: string | null;
  /** 寻址风格：true=path-style（默认），false=virtual-hosted-style（仅 S3）。 */
  pathStyle: boolean;
  host: string;
  /** 端口；0 表示使用协议默认值。 */
  port: number;
  basePath: string;
  /** 用户名（FTP/FTPS/SMB；密码在保险库）。 */
  username: string;
  options: FileAccountOptions;
  sortOrder: number;
  createdAt: string;
  updatedAt: string;
}

// ---------------------------------------------------------------------------
// 展示辅助（文件页目标树 / MCP 绑定列表共用）
// ---------------------------------------------------------------------------

/** 协议的展示名：S3 / FTP / FTPS / SMB / NFS。 */
export function fileBackendLabel(kind: FileBackendKind): string {
  return kind.toUpperCase();
}

/** 账号的目标信息：S3 的 bucket（缺省用 endpoint）、SMB 的共享名、NFS 的导出路径、FTP 的主机。 */
export function fileAccountDetail(a: FileAccount): string {
  if (a.kind === "s3") return a.bucket || a.endpoint;
  if (a.kind === "smb" || a.kind === "nfs") return a.bucket;
  return a.host;
}

/** 账号的展示文案：名称 + 协议 + 目标，如「备份桶 (S3 · my-bucket)」。 */
export function fileAccountLabel(a: FileAccount): string {
  const protocol = fileBackendLabel(a.kind);
  const detail = fileAccountDetail(a);
  return detail ? `${a.name} (${protocol} · ${detail})` : `${a.name} (${protocol})`;
}

// ---------------------------------------------------------------------------
// 账号 CRUD
// ---------------------------------------------------------------------------

export function fileAccountList(): Promise<FileAccount[]> {
  return invoke<FileAccount[]>("file_account_list");
}

export function fileAccountSave(account: FileAccount): Promise<void> {
  return invoke<void>("file_account_save", { account });
}

export function fileAccountDelete(id: string): Promise<void> {
  return invoke<void>("file_account_delete", { id });
}

// ---------------------------------------------------------------------------
// 连接生命周期
// ---------------------------------------------------------------------------

/** 连接到文件账号，返回 backendId（后续文件操作用它引用）。 */
export function fileConnect(accountId: string): Promise<string> {
  return invoke<string>("file_connect", { accountId });
}

/** 已连接后端的初始浏览路径（FTP 为 PWD；SMB/NFS 为起始子目录；S3 为 ""）。 */
export function filePwd(backendId: string): Promise<string> {
  return invoke<string>("file_pwd", { backendId });
}

export function fileDisconnect(backendId: string): Promise<void> {
  return invoke<void>("file_disconnect", { backendId });
}

// ---------------------------------------------------------------------------
// 文件操作
// ---------------------------------------------------------------------------

export function fileList(backendId: string, path: string): Promise<FileEntry[]> {
  return invoke<FileEntry[]>("file_list", { backendId, path });
}

export function fileStat(backendId: string, path: string): Promise<FileMeta> {
  return invoke<FileMeta>("file_stat", { backendId, path });
}

export function fileMkdir(backendId: string, path: string): Promise<void> {
  return invoke<void>("file_mkdir", { backendId, path });
}

export function fileRename(
  backendId: string,
  oldpath: string,
  newpath: string,
): Promise<void> {
  return invoke<void>("file_rename", { backendId, oldpath, newpath });
}

export function fileRemove(backendId: string, path: string, isDir: boolean): Promise<void> {
  return invoke<void>("file_remove", { backendId, path, isDir });
}

export interface FileDownloadParams {
  backendId: string;
  remotePath: string;
  localPath: string;
  taskId: string;
}

export interface FileUploadParams {
  backendId: string;
  localPath: string;
  remotePath: string;
  taskId: string;
}

export function fileDownload(params: FileDownloadParams): Promise<void> {
  return invoke<void>("file_download", { params });
}

export function fileUpload(params: FileUploadParams): Promise<void> {
  return invoke<void>("file_upload", { params });
}
