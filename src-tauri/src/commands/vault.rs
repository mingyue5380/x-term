//! 凭据保险库（vault）相关命令。
//!
//! 负责保险库的创建、解锁、状态查询，以及凭据（密码/私钥文本）的保存、读取、删除。
//!
//! 凭据在数据库中以加密 blob 形式存于 `credentials` 表，明文 JSON 结构见
//! [`CredentialInput`]。

use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager, State};

use crate::error::{AppError, AppResult};
use crate::state::AppState;
use crate::storage::secure::CredentialVault;
use crate::windows::{EVENT_VAULT_LOCKED, EVENT_VAULT_UNLOCKED};

/// 凭据保险库是否已存在（用户是否设置过主密码）。
#[tauri::command]
pub fn vault_exists(state: State<'_, AppState>) -> AppResult<bool> {
    Ok(CredentialVault::exists(&state.data_dir))
}

/// 首次创建保险库（设置主密码）。
///
/// 要求保险库尚不存在。async：Argon2id 密钥派生（m=19MiB）单次可达数十至
/// 数百毫秒（低配机/杀软环境更久），同步命令在主线程执行会冻结整个 UI。
#[tauri::command]
pub async fn vault_create(passphrase: String, state: State<'_, AppState>) -> AppResult<()> {
    let result = vault_create_impl(passphrase, state.inner()).await;
    // 审计：创建保险库，成功与失败都留痕（主密码不进审计）。
    audit_vault(
        state.inner(),
        "vault_create",
        "保险库",
        "创建保险库".into(),
        &result,
    );
    result
}

/// [`vault_create`] 的实现（审计包装见命令本体）。
async fn vault_create_impl(passphrase: String, state: &AppState) -> AppResult<()> {
    if passphrase.len() < 6 {
        return Err(AppError::InvalidInput("主密码至少 6 位".into()));
    }
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        if CredentialVault::exists(&state.data_dir) {
            return Err(AppError::InvalidInput(
                "保险库已存在，请使用解锁功能".into(),
            ));
        }
        let vault = CredentialVault::create(&state.data_dir, &passphrase)?;
        state.set_vault(vault);
        Ok(())
    })
    .await
    .map_err(|e| AppError::Ssh(format!("保险库创建任务失败: {}", e)))?
}

/// 用主密码解锁已存在的保险库。
///
/// async：同 [`vault_create`]，Argon2id 派生不在主线程执行。
#[tauri::command]
pub async fn vault_unlock(passphrase: String, state: State<'_, AppState>) -> AppResult<()> {
    let result = vault_unlock_impl(passphrase, state.inner()).await;
    // 审计：解锁成功与失败都留痕（主密码不进审计）——连续失败往往是有人在试密码。
    audit_vault(
        state.inner(),
        "vault_unlock",
        "保险库",
        "解锁保险库".into(),
        &result,
    );
    if result.is_ok() {
        // 多窗口：其它窗口还停在解锁页，通知它们保险库已解锁、可以回主界面了。
        let _ = state.app.emit(EVENT_VAULT_UNLOCKED, ());
    }
    result
}

/// [`vault_unlock`] 的实现（审计包装见命令本体）。
async fn vault_unlock_impl(passphrase: String, state: &AppState) -> AppResult<()> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let vault = CredentialVault::unlock(&state.data_dir, &passphrase)?;
        state.set_vault(vault);
        Ok(())
    })
    .await
    .map_err(|e| AppError::Ssh(format!("保险库解锁任务失败: {}", e)))?
}

/// 查询保险库是否已解锁（运行时状态）。
#[tauri::command]
pub fn vault_unlocked(state: State<'_, AppState>) -> AppResult<bool> {
    Ok(state.vault_ready())
}

/// 锁定保险库：清除内存中的主密钥，之后需重新输入主密码解锁。
///
/// 温和锁定：**不断开**已建立的连接（终端/SFTP/隧道/MySQL 继续工作），仅使
/// 所有需要凭据的操作（新建连接、读取凭据等）在解锁前不可用。
/// `CredentialVault` Drop 时自动 zeroize 主密钥。
#[tauri::command]
pub fn vault_lock(state: State<'_, AppState>) -> AppResult<()> {
    let result = vault_lock_impl(state.inner());
    audit_vault(
        state.inner(),
        "vault_lock",
        "保险库",
        "锁定保险库".into(),
        &result,
    );
    result
}

/// [`vault_lock`] 的实现（审计包装见命令本体）。
fn vault_lock_impl(state: &AppState) -> AppResult<()> {
    if !state.vault_ready() {
        return Err(AppError::Auth("保险库尚未解锁，无需锁定".into()));
    }
    *state.vault.write() = None;
    log::info!("[vault] 保险库已锁定（主密钥已清除，已建立的连接保持）");
    // 多窗口：锁定是整个应用的锁定，其它窗口也要回到解锁页。
    let _ = state.app.emit(EVENT_VAULT_LOCKED, ());
    Ok(())
}

/// 审计：保险库 / 凭据操作，成功与失败都留痕（失败带原因，见 [`crate::audit`]）。
///
/// 详情里只放错误原因——主密码、凭据明文、私钥口令一律不进审计。
fn audit_vault<T>(state: &AppState, action: &str, target: &str, summary: String, result: &AppResult<T>) {
    use crate::audit::{self, category, Event};
    audit::record(
        state,
        Event {
            category: category::SECURITY,
            source: "vault".into(),
            action: action.into(),
            target: target.into(),
            summary,
            detail: match result {
                Ok(_) => serde_json::json!({}),
                Err(e) => serde_json::json!({ "error": e.to_string() }),
            },
            result: if result.is_ok() { "ok" } else { "error" },
            approval: None,
            duration_ms: None,
        },
    );
}

// ---------------------------------------------------------------------------
// 凭据 CRUD
// ---------------------------------------------------------------------------

/// 前端提交的凭据输入。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialInput {
    /// 可选 id；为空时自动生成。
    pub id: Option<String>,
    /// 显示名称。
    pub name: String,
    /// `"password"` 或 `"private_key_text"`。
    pub kind: String,
    /// 明文内容。
    pub value: String,
    /// 私钥的 passphrase（密码类型忽略）。
    #[serde(default)]
    pub passphrase: Option<String>,
}

/// 凭据查询返回（不含明文）。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialView {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub created_at: String,
}

/// 保存一条凭据（加密后入库）。返回凭据 id。
///
/// async + `spawn_blocking`：AES 加密 + SQLite 写入都属阻塞操作，跑在主线程会冻结 UI。
#[tauri::command]
pub async fn credential_save(
    input: CredentialInput,
    state: State<'_, AppState>,
) -> AppResult<String> {
    // 审计要用的字段先取出来（input 会被 move 进后台任务）；明文与口令不进审计。
    let cred_name = input.name.clone();
    let cred_kind = input.kind.clone();
    let app = state.app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        // 取保险库（持锁到序列化完成为止）。
        let vault_guard = state.vault_read()?;
        let vault = vault_guard
            .as_ref()
            .ok_or_else(|| AppError::Auth("保险库未解锁".into()))?;

        // 构造明文 payload。
        let payload = serde_json::json!({
            "kind": input.kind,
            "value": input.value,
            "passphrase": input.passphrase,
        });
        let payload_str = serde_json::to_string(&payload)?;
        let blob = vault.encrypt_str(&payload_str)?;
        let enc_data = CredentialVault::encode_blob(&blob)?;

        let id = input.id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let now = chrono::Utc::now().to_rfc3339();
        drop(vault_guard); // 释放锁再操作 DB。

        let conn = state.conn()?;
        conn.execute(
            "INSERT INTO credentials (id, name, enc_data, created_at, kind) VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, enc_data = excluded.enc_data, kind = excluded.kind",
            rusqlite::params![id, input.name, enc_data, now, input.kind],
        )?;
        Ok(id)
    })
    .await
    .map_err(|e| AppError::Storage(format!("保存凭据任务失败: {}", e)))?;
    audit_vault(
        state.inner(),
        "credential_save",
        &cred_name,
        format!("保存凭据 {cred_name}（{cred_kind}）"),
        &result,
    );
    result
}

/// 列出所有凭据（不含明文，直接读 DB 的 kind 列，不解密）。
#[tauri::command]
pub async fn credential_list(state: State<'_, AppState>) -> AppResult<Vec<CredentialView>> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, name, kind, created_at FROM credentials ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            let kind: String = r.get(2).unwrap_or_else(|_| "password".into());
            Ok(CredentialView {
                id: r.get(0)?,
                name: r.get(1)?,
                kind,
                created_at: r.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
    .await
    .map_err(|e| AppError::Storage(format!("读取凭据列表任务失败: {}", e)))?
}

/// 重命名凭据（仅改名称，不动密文）。
#[tauri::command]
pub async fn credential_rename(
    id: String,
    name: String,
    state: State<'_, AppState>,
) -> AppResult<()> {
    let new_name = name.clone();
    let app = state.app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        conn.execute(
            "UPDATE credentials SET name = ?1 WHERE id = ?2",
            rusqlite::params![name, id],
        )?;
        Ok(())
    })
    .await
    .map_err(|e| AppError::Storage(format!("重命名凭据任务失败: {}", e)))?;
    audit_vault(
        state.inner(),
        "credential_rename",
        &new_name,
        format!("重命名凭据为 {new_name}"),
        &result,
    );
    result
}

/// 取得一条凭据的明文（仅用于内部测试 / 高级场景；前端 UI 通常不需要）。
#[tauri::command]
pub async fn credential_get(id: String, state: State<'_, AppState>) -> AppResult<String> {
    let app = state.app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        // 先读完并释放连接，再取保险库读锁：避免持 vault 读锁去等连接池
        // （池耗尽最坏 5s），把 vault_lock 的写锁一并卡住。
        let enc_data = {
            let conn = state.conn()?;
            match conn.query_row(
                "SELECT enc_data FROM credentials WHERE id = ?1",
                [&id],
                |r| r.get::<_, String>(0),
            ) {
                Ok(s) => s,
                Err(rusqlite::Error::QueryReturnedNoRows) => {
                    return Err(AppError::NotFound(format!("凭据 {} 不存在", id)));
                }
                Err(e) => return Err(e.into()),
            }
        };
        let vault_guard = state.vault_read()?;
        let vault = vault_guard
            .as_ref()
            .ok_or_else(|| AppError::Auth("保险库未解锁".into()))?;
        let blob = CredentialVault::decode_blob(&enc_data)?;
        let plain = vault.decrypt_str(&blob)?;
        Ok(plain)
    })
    .await
    .map_err(|e| AppError::Storage(format!("读取凭据任务失败: {}", e)))?
}

/// 删除一条凭据。
#[tauri::command]
pub async fn credential_delete(id: String, state: State<'_, AppState>) -> AppResult<()> {
    // 审计用：删除前先查出凭据名（删完就查不到了）；查不到时用 id。
    let cred_name = state
        .conn()
        .ok()
        .and_then(|conn| {
            conn.query_row(
                "SELECT name FROM credentials WHERE id = ?1",
                [&id],
                |r| r.get::<_, String>(0),
            )
            .ok()
        })
        .unwrap_or_else(|| id.clone());
    let app = state.app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let conn = state.conn()?;
        conn.execute("DELETE FROM credentials WHERE id = ?1", [&id])?;
        Ok(())
    })
    .await
    .map_err(|e| AppError::Storage(format!("删除凭据任务失败: {}", e)))?;
    audit_vault(
        state.inner(),
        "credential_delete",
        &cred_name,
        format!("删除凭据 {cred_name}"),
        &result,
    );
    result
}
