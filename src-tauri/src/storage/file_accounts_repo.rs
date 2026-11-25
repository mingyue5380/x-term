//! 文件账号（file_accounts）的 CRUD 与凭据读取。
//!
//! 一条 file_account 记录一个远程文件后端连接，`kind` 决定协议：
//! - `s3`：S3 / 兼容对象存储（access_key + secret_key）
//! - `ftp` / `ftps`：FTP / FTPS（username + password，可匿名）
//! - `smb`：SMB2/3（username + password + domain，可来宾）
//! - `nfs`：NFSv3/4.x（AUTH_SYS，无凭据）
//!
//! 凭据复用 `credentials` 表（由 `credential_save` 写入），blob 明文 JSON 为两层结构：
//! 外层 `{"kind":"<kind>","value":"<内层JSON>"}`。S3 内层为
//! `{"access_key":"...","secret_key":"..."}`；FTP/SMB 内层为 `{"password":"..."}`
//! （kind=`file_credential`）。用户名不是机密，直接存在账号行上，便于编辑时回显。
//! 通过 [`fetch_s3_credential`] / [`fetch_file_password`] 解密读取
//! （范式同 `database::mysql::fetch_mysql_password`）。

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};
use crate::storage::db::DbConn;
use crate::storage::secure::CredentialVault;

// ===========================================================================
// 数据模型
// ===========================================================================

/// 文件账号的协议级可选项（序列化为 `file_accounts.options` 的 JSON）。
///
/// 所有字段都有 `Default`，旧账号/旧备份缺少该列或字段时自动取默认值。
/// 不同协议只使用其中相关的子集，未使用字段保持默认。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FileAccountOptions {
    /// FTPS：true=隐式（TLS 从连接建立即开始，默认端口 990）；
    /// false=显式（AUTH TLS，默认端口 21）。
    pub implicit_tls: bool,
    /// FTPS：接受无效/自签名服务器证书（默认严格校验系统根证书）。
    pub accept_invalid_certs: bool,
    /// SMB：域（空=本地/工作组）。
    pub domain: String,
    /// NFS：协议版本，"3" | "4.0" | "4.1" | "4.2"（空按 "3"）。
    pub nfs_version: String,
    /// NFS：AUTH_SYS UID（None=系统默认；Windows 默认 65534）。
    pub uid: Option<u32>,
    /// NFS：AUTH_SYS GID（None=系统默认；Windows 默认 65534）。
    pub gid: Option<u32>,
    /// NFS：true=使用非特权源端口（export 配置了 insecure 时需要）。
    pub noresvport: bool,
    /// NFS：MOUNT 协议端口（None=通过 portmapper 发现）。
    pub mount_port: Option<u16>,
}

/// 一个文件账号配置（对应 file_accounts 表一行）。
///
/// `bucket` 按协议复用：
/// - S3：bucket 名
/// - SMB：共享名（Share）
/// - NFS：导出路径（Export path）
/// - FTP/FTPS：未使用
///
/// `base_path` 为登录后的初始目录（FTP）或共享/导出内的起始子目录（SMB/NFS）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileAccount {
    pub id: String,
    pub name: String,
    /// 后端种类：`s3` / `ftp` / `ftps` / `smb` / `nfs`。
    pub kind: String,
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub credential_id: Option<String>,
    /// 寻址风格：true=path-style（默认），false=virtual-hosted-style（仅 S3）。
    /// 带端口/路径前缀的自定义 endpoint（MinIO 等）应保持 true。
    #[serde(default = "default_path_style")]
    pub path_style: bool,
    /// 主机名/IP（FTP/FTPS/SMB/NFS）。
    #[serde(default)]
    pub host: String,
    /// 端口；0 表示使用协议默认值。
    #[serde(default)]
    pub port: u16,
    /// 初始目录 / 起始子目录。
    #[serde(default)]
    pub base_path: String,
    /// 用户名（FTP/FTPS/SMB；非机密，密码在 credentials 表）。
    #[serde(default)]
    pub username: String,
    /// 协议级可选项（FTPS/SMB/NFS）。
    #[serde(default)]
    pub options: FileAccountOptions,
    pub sort_order: i64,
    pub created_at: String,
    pub updated_at: String,
}

fn default_path_style() -> bool {
    true
}

/// `credentials.enc_data` 解密后的外层 JSON 结构（credential_save 统一格式）。
#[derive(Debug, Deserialize)]
struct CredentialPayload {
    kind: String,
    value: String,
}

/// S3 凭据内层 JSON（存在 CredentialPayload.value 里）。
#[derive(Debug, Deserialize)]
struct S3CredentialValue {
    access_key: String,
    secret_key: String,
}

/// FTP/SMB 凭据内层 JSON（存在 CredentialPayload.value 里）。
#[derive(Debug, Deserialize)]
struct FileCredentialValue {
    #[serde(default)]
    password: String,
}

// ===========================================================================
// CRUD
// ===========================================================================

/// 列出所有文件账号，按 `sort_order`、`name` 升序排列。
pub fn list_file_accounts(conn: &DbConn) -> AppResult<Vec<FileAccount>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, kind, endpoint, region, bucket, credential_id, \
         path_style, host, port, base_path, username, options, \
         sort_order, created_at, updated_at \
         FROM file_accounts ORDER BY sort_order ASC, name ASC",
    )?;
    let rows = stmt.query_map([], row_to_account)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// 根据 id 取单个文件账号；不存在返回 `None`。
pub fn get_file_account(conn: &DbConn, id: &str) -> AppResult<Option<FileAccount>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, kind, endpoint, region, bucket, credential_id, \
         path_style, host, port, base_path, username, options, \
         sort_order, created_at, updated_at \
         FROM file_accounts WHERE id = ?1",
    )?;
    let mut rows = stmt.query_map([id], row_to_account)?;
    if let Some(r) = rows.next() {
        Ok(Some(r?))
    } else {
        Ok(None)
    }
}

/// 新增或更新文件账号（UPSERT）。
pub fn upsert_file_account(conn: &DbConn, a: &FileAccount) -> AppResult<()> {
    let options = serde_json::to_string(&a.options)?;
    conn.execute(
        "INSERT INTO file_accounts (id, name, kind, endpoint, region, bucket, \
         credential_id, path_style, host, port, base_path, username, options, \
         sort_order, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16) \
         ON CONFLICT(id) DO UPDATE SET \
         name=excluded.name, kind=excluded.kind, endpoint=excluded.endpoint, \
         region=excluded.region, bucket=excluded.bucket, \
         credential_id=excluded.credential_id, path_style=excluded.path_style, \
         host=excluded.host, port=excluded.port, base_path=excluded.base_path, \
         username=excluded.username, options=excluded.options, \
         sort_order=excluded.sort_order, updated_at=excluded.updated_at",
        params![
            a.id,
            a.name,
            a.kind,
            a.endpoint,
            a.region,
            a.bucket,
            a.credential_id,
            a.path_style as i64,
            a.host,
            a.port as i64,
            a.base_path,
            a.username,
            options,
            a.sort_order,
            a.created_at,
            a.updated_at,
        ],
    )?;
    Ok(())
}

/// 删除文件账号（按 id）。
pub fn delete_file_account(conn: &DbConn, id: &str) -> AppResult<()> {
    conn.execute("DELETE FROM file_accounts WHERE id = ?1", params![id])?;
    Ok(())
}

// ===========================================================================
// 凭据读取
// ===========================================================================

/// 从 `credentials` 表取出指定 id 的加密 blob，解密并解析外层 payload。
fn fetch_credential_payload(
    conn: &DbConn,
    cred_id: &str,
    vault: &CredentialVault,
) -> AppResult<CredentialPayload> {
    let enc_data: String = match conn.query_row(
        "SELECT enc_data FROM credentials WHERE id = ?1",
        params![cred_id],
        |r| r.get::<_, String>(0),
    ) {
        Ok(s) => s,
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            return Err(AppError::NotFound(format!("凭据 {} 不存在", cred_id)));
        }
        Err(e) => return Err(e.into()),
    };
    let blob = CredentialVault::decode_blob(&enc_data)?;
    let plain = vault.decrypt_str(&blob)?;
    serde_json::from_str(&plain)
        .map_err(|e| AppError::Auth(format!("解析凭据 payload 失败: {}", e)))
}

/// 读取 S3 凭据（access_key, secret_key）。
///
/// 约定凭据由 `credential_save` 写入：`kind = "s3_credential"`，`value` 为 JSON
/// 字符串 `{"access_key":"...","secret_key":"..."}`。
pub fn fetch_s3_credential(
    conn: &DbConn,
    cred_id: &str,
    vault: &CredentialVault,
) -> AppResult<(String, String)> {
    let payload = fetch_credential_payload(conn, cred_id, vault)?;
    if payload.kind != "s3_credential" {
        return Err(AppError::Auth(format!(
            "凭据类型不匹配：期望 s3_credential，实际 {}",
            payload.kind
        )));
    }
    let value: S3CredentialValue = serde_json::from_str(&payload.value)
        .map_err(|e| AppError::Auth(format!("解析 S3 凭据 value 失败: {}", e)))?;
    Ok((value.access_key, value.secret_key))
}

/// 读取 FTP/FTPS/SMB 密码。
///
/// 约定凭据：`kind = "file_credential"`，`value` 为 JSON 字符串
/// `{"password":"..."}`。用户名不存在这里（见 [`FileAccount::username`]）。
pub fn fetch_file_password(
    conn: &DbConn,
    cred_id: &str,
    vault: &CredentialVault,
) -> AppResult<String> {
    let payload = fetch_credential_payload(conn, cred_id, vault)?;
    if payload.kind != "file_credential" {
        return Err(AppError::Auth(format!(
            "凭据类型不匹配：期望 file_credential，实际 {}",
            payload.kind
        )));
    }
    let value: FileCredentialValue = serde_json::from_str(&payload.value)
        .map_err(|e| AppError::Auth(format!("解析文件凭据 value 失败: {}", e)))?;
    Ok(value.password)
}

// ===========================================================================
// 辅助
// ===========================================================================

/// 把一行映射为 [`FileAccount`]。
fn row_to_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileAccount> {
    let path_style: i64 = row.get(7)?;
    let port: i64 = row.get(9)?;
    let options_json: String = row.get(12)?;
    let options = serde_json::from_str(&options_json).unwrap_or_else(|e| {
        log::warn!(
            "[file_accounts] 解析 options JSON 失败，按默认值处理: {}",
            e
        );
        FileAccountOptions::default()
    });
    Ok(FileAccount {
        id: row.get(0)?,
        name: row.get(1)?,
        kind: row.get(2)?,
        endpoint: row.get(3)?,
        region: row.get(4)?,
        bucket: row.get(5)?,
        credential_id: row.get(6)?,
        path_style: path_style != 0,
        host: row.get(8)?,
        port: port.clamp(0, u16::MAX as i64) as u16,
        base_path: row.get(10)?,
        username: row.get(11)?,
        options,
        sort_order: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_camel_case_roundtrip() {
        let json = r#"{
            "implicitTls": true,
            "acceptInvalidCerts": true,
            "domain": "CORP",
            "nfsVersion": "4.1",
            "uid": 1000,
            "gid": 1001,
            "noresvport": true,
            "mountPort": 20048
        }"#;
        let opts: FileAccountOptions = serde_json::from_str(json).unwrap();
        assert!(opts.implicit_tls);
        assert!(opts.accept_invalid_certs);
        assert_eq!(opts.domain, "CORP");
        assert_eq!(opts.nfs_version, "4.1");
        assert_eq!(opts.uid, Some(1000));
        assert_eq!(opts.gid, Some(1001));
        assert!(opts.noresvport);
        assert_eq!(opts.mount_port, Some(20048));

        let encoded = serde_json::to_string(&opts).unwrap();
        assert!(encoded.contains("\"implicitTls\":true"));
        assert!(encoded.contains("\"mountPort\":20048"));
    }

    #[test]
    fn options_default_for_missing_json() {
        let opts: FileAccountOptions = serde_json::from_str("{}").unwrap();
        assert!(!opts.implicit_tls);
        assert!(!opts.accept_invalid_certs);
        assert_eq!(opts.domain, "");
        assert_eq!(opts.nfs_version, "");
        assert_eq!(opts.uid, None);
        assert_eq!(opts.gid, None);
        assert!(!opts.noresvport);
        assert_eq!(opts.mount_port, None);
    }

    /// 旧账号 / 旧备份没有 host/port/base_path/username/options 字段，必须能反序列化。
    #[test]
    fn old_account_json_uses_defaults() {
        let json = r#"{
            "id": "a1",
            "name": "旧 S3",
            "kind": "s3",
            "endpoint": "https://s3.amazonaws.com",
            "region": "us-east-1",
            "bucket": "b",
            "credentialId": null,
            "pathStyle": true,
            "sortOrder": 0,
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:00:00Z"
        }"#;
        let a: FileAccount = serde_json::from_str(json).unwrap();
        assert_eq!(a.host, "");
        assert_eq!(a.port, 0);
        assert_eq!(a.base_path, "");
        assert_eq!(a.username, "");
        assert_eq!(a.options.nfs_version, "");
    }
}
