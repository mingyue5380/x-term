//! MCP 的已认证 SSH 连接缓存（按会话配置各缓存一条）。
//!
//! 一次 SSH 握手（TCP、密钥交换、认证）要走好几个网络往返；目标机启用动态口令时
//! 还要等用户在弹窗里输入。此前「会话配置」「多机」模式的每次 `exec_ssh` 都完整走
//! 一遍：AI 连续执行几十条命令时既慢，又会反复弹验证码，并发调用时还容易撞上
//! 服务端的未认证连接数上限（`MaxStartups`）。本模块把**已认证的传输层**缓存下来
//! 复用——每条命令仍在自己新开的 exec 通道里执行（各命令互不影响、不保留 `cd` /
//! 环境变量之类的 shell 状态），只是省掉了握手与认证。
//!
//! # 使用方
//! - [`crate::mcp::exec`]：「会话配置」「多机」模式的 `exec_ssh`，入口是 [`exec`]。
//! - [`crate::mcp::bastion`]：堡垒机模式的「基础连接」——在其上开 PTY 通道进出
//!   资产主机，MFA 只在建立基础连接时输一次。
//!
//! # 生命周期
//! - 键是会话配置 id。取用时核对归属、地址、账号与凭据指纹（密码的 SHA-256 /
//!   公钥指纹，见 [`credential_tag`]）：用户改了配置或密码 / 密钥，缓存里的连接就
//!   不再对应当前配置，移出缓存并按新配置重建。
//! - 空闲超过「连接保持」时长由回收任务移出缓存（[`release_idle`]）；多机模式热
//!   切换时移出授权集合的机器立即移出（[`retain_only`]）；服务停止时全断
//!   （[`drain`]）。
//! - 连接计数与 [`crate::ssh::session::SshSession`] 的 `conn_refs` 同语义：缓存自身
//!   占 1，使用方（在途的 exec 通道、堡垒机目标会话）各占 1。「移出缓存」只是让
//!   新调用拿不到它；仍有使用方时传输层不断开，最后一个使用方离开时才 disconnect。
//!   于是回收空闲连接、热切换移出机器都不会掐断正在执行的命令。
//!
//! # 服务端拒绝再开通道
//! 并发调用多时，同一条连接上的通道数可能达到服务端上限（OpenSSH 的
//! `MaxSessions`）。此时这条命令改用一条**一次性的**专用连接执行（用完即断）——
//! 即引入连接缓存之前的行为，保证并发再多也不会因为复用而执行不了。
//!
//! # 可测试性
//! 缓存与重试逻辑对传输层只有一个很薄的要求（[`Transport`]）：生产环境是 russh
//! 连接（[`SharedTransport`]）；测试用包着本地回环连接的假传输层，不需要 Tauri
//! 的 AppState 就能验证取用 / 移出 / 重试 / 兜底的完整行为。

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use russh::client::Handle;
use russh::Disconnect;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;

use crate::error::{AppError, AppResult};
use crate::ssh::client::{self, AuthMethod};
use crate::ssh::session::SharedTransport;
use crate::state::AppState;
use crate::storage::sessions_repo::Session;

/// 「连接保持」时长的配置上限（分钟），防止误配成天文数字。
pub const MAX_KEEP_MINUTES: u32 = 24 * 60;

/// 默认「连接保持」时长（分钟）。
const DEFAULT_KEEP_MINUTES: u32 = 30;

/// 在已认证连接上开 exec 通道的等待上限。
///
/// 正常只需一个网络往返。连接半开（对端静默掉线、无 FIN）时 `channel_open_session`
/// 会一直等回复；超时按「连接已失效」处理，换一条新连接重来。
const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(20);

/// 收尾等待上限：关闭 exec 通道、断开已移出缓存的传输层。超时即放弃等待——卡住
/// 的连接随 Handle 释放被清理，不能让它拖住整个工具调用。
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

// ===========================================================================
// 归属 / 身份
// ===========================================================================

/// 连接的归属，决定空闲回收的判定方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// `exec_ssh`（会话配置 / 多机模式）：空闲超过「连接保持」时长即移出缓存。
    Exec,
    /// 堡垒机基础连接：仍有目标会话复用时不能移出缓存（否则下一次开通道又要
    /// 重新认证 / 弹 MFA）。是否空闲由堡垒机模块按「是否还有目标会话」判定。
    Bastion,
}

/// 一条缓存连接的身份与状态（不含传输层，判定逻辑可脱离真实连接单测）。
#[derive(Debug)]
pub struct ConnMeta {
    pub owner: Owner,
    pub config_id: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// 凭据指纹（见 [`credential_tag`]）。只用于判断「凭据是否变过」，不落日志。
    pub cred_tag: String,
    /// 最近一次使用开始或结束的时刻（空闲回收的计时起点）。
    pub last_used: Instant,
    /// 已移出缓存：使用方归零时断开传输层。
    pub retired: bool,
}

impl ConnMeta {
    /// 这条缓存连接是否就是「`config` + 凭据指纹」描述的那条：归属、配置 id、
    /// 地址、账号全部一致才算；`cred_tag` 给出时还要求凭据没变。
    ///
    /// `cred_tag` 为 `None` = 不比对凭据（堡垒机基础连接沿用原有语义：只认配置）。
    pub fn matches(&self, owner: Owner, config: &Session, cred_tag: Option<&str>) -> bool {
        self.owner == owner
            && self.config_id == config.id
            && self.host == config.host
            && self.port == config.port
            && self.username == config.username
            && match cred_tag {
                Some(tag) => self.cred_tag == tag,
                None => true,
            }
    }

    /// 是否已空闲满 `keep`。
    pub fn is_idle_for(&self, now: Instant, keep: Duration) -> bool {
        now.saturating_duration_since(self.last_used) >= keep
    }

    /// 日志用的「账号@地址」。
    fn label(&self) -> String {
        format!("{}@{}:{}", self.username, self.host, self.port)
    }
}

/// 凭据指纹：判断「密码 / 密钥是否变过」用。只驻留内存，不写日志、不落盘。
///
/// - 密码：密码（含预填的二次认证验证码）的 SHA-256；
/// - 私钥：公钥指纹——口令只影响解密、不参与认证，公钥不变即视为同一凭据。
pub fn credential_tag(auth: &AuthMethod) -> AppResult<String> {
    match auth {
        AuthMethod::Password(pa) => {
            let mut hasher = Sha256::new();
            hasher.update(pa.password.as_bytes());
            hasher.update([0]);
            hasher.update(pa.otp.as_deref().unwrap_or("").as_bytes());
            Ok(format!("password:{}", hex::encode(hasher.finalize())))
        }
        AuthMethod::PrivateKey { key_data, .. } => {
            let public = key_data
                .clone_public_key()
                .map_err(|e| AppError::Auth(format!("读取私钥对应的公钥失败: {}", e)))?;
            Ok(format!("key:{}", public.fingerprint()))
        }
    }
}

// ===========================================================================
// 传输层抽象
// ===========================================================================

/// [`Transport::exec`] 返回的 future。
type ExecFuture<'a> = Pin<Box<dyn Future<Output = ExecOutcome> + Send + 'a>>;

/// 缓存连接持有的传输层。
///
/// 生产环境是 [`SharedTransport`]（russh 连接）。抽成 trait 是为了让缓存的取用 /
/// 移出 / 重试逻辑可以用假传输层做测试，不必构造 Tauri 的 AppState。
pub trait Transport: Send + Sync + 'static {
    /// 传输层是否已被对端关闭。
    fn is_closed(&self) -> bool;
    /// 连接计数：缓存自身占 1，使用方各占 1（见模块说明）。
    fn conn_refs(&self) -> &AtomicUsize;
    /// 断开传输层（后台执行，不阻塞调用方）。
    fn disconnect(&self);
    /// 在这条连接上新开 exec 通道执行一条命令（实现见本模块的 `exec_on`）。
    fn exec<'a>(
        &'a self,
        command: &'a str,
        deadline: tokio::time::Instant,
        timeout: Duration,
    ) -> ExecFuture<'a>;
}

impl Transport for SharedTransport {
    fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }

    fn conn_refs(&self) -> &AtomicUsize {
        &self.conn_refs
    }

    fn disconnect(&self) {
        disconnect_async(clone_transport(self));
    }

    fn exec<'a>(
        &'a self,
        command: &'a str,
        deadline: tokio::time::Instant,
        timeout: Duration,
    ) -> ExecFuture<'a> {
        Box::pin(exec_on(&self.handle, command, deadline, timeout))
    }
}

// ===========================================================================
// 缓存条目与使用凭证
// ===========================================================================

/// 复制通道所需的共享部件的克隆（字段全是 Arc / String，克隆廉价）。
pub fn clone_transport(t: &SharedTransport) -> SharedTransport {
    SharedTransport {
        handle: t.handle.clone(),
        session_config_id: t.session_config_id.clone(),
        app: t.app.clone(),
        disconnect_key: t.disconnect_key.clone(),
        disconnect_reasons: t.disconnect_reasons.clone(),
        conn_refs: t.conn_refs.clone(),
    }
}

/// 缓存中的一条已认证连接。
struct ConnEntry<T: Transport> {
    meta: parking_lot::Mutex<ConnMeta>,
    /// 已认证的传输层，**不打开任何常驻 channel**。
    transport: Arc<T>,
}

impl<T: Transport> ConnEntry<T> {
    /// 日志用的「账号@地址」。
    fn label(&self) -> String {
        self.meta.lock().label()
    }

    /// 登记为「已移出缓存」，并归还缓存自身占的那一个连接计数。
    ///
    /// 归还后已无使用方（计数归零）→ 现在就断开传输层；仍有使用方则留给最后
    /// 离开的那个（[`ConnUse::drop`] / `SshSession::close`）去断，正在执行的
    /// 命令不受影响。
    fn retire(self: Arc<Self>) {
        if retire_ref(&self.meta, self.transport.conn_refs()) {
            log::info!("[mcp] 已断开缓存连接：{}", self.label());
            self.transport.disconnect();
        } else {
            log::info!(
                "[mcp] 缓存连接已移出，等在途调用结束后断开：{}",
                self.label()
            );
        }
    }
}

/// 登记为「已移出缓存」，并归还缓存自身占的那一个连接计数。
///
/// 返回传输层是否该由调用方断开（归还后已无使用方）。一条连接只会从缓存里摘
/// 出来一次：重复调用直接返回 false、不再归还——否则会多减一次计数，可能在
/// 仍有使用方时就把传输层断掉。
fn retire_ref(meta: &parking_lot::Mutex<ConnMeta>, conn_refs: &AtomicUsize) -> bool {
    let mut meta = meta.lock();
    if meta.retired {
        return false;
    }
    meta.retired = true;
    conn_refs.fetch_sub(1, Ordering::AcqRel) == 1
}

/// 使用方归还其占的连接计数，并把空闲计时起点重置为此刻。
///
/// 返回传输层是否该由调用方断开：连接已被移出缓存、且这是最后一个使用方。
///
/// 与 [`retire_ref`] 一样，标记与计数在**同一把锁内**读改——两者并发时，两边
/// 只有一边会看到「已移出 && 自己是最后一个」。
fn drop_ref(meta: &parking_lot::Mutex<ConnMeta>, conn_refs: &AtomicUsize) -> bool {
    let mut meta = meta.lock();
    meta.last_used = Instant::now();
    let was_last = conn_refs.fetch_sub(1, Ordering::AcqRel) == 1;
    meta.retired && was_last
}

/// 一条缓存连接的使用凭证：构造时连接计数 +1，drop 时 -1。
///
/// 持有期间这条连接不会被真正断开——即使它已被移出缓存（回收空闲 / 热切换 /
/// 服务停止），也会等到本凭证 drop、且再无其它使用方时才 disconnect。
pub struct ConnUse<T: Transport> {
    entry: Arc<ConnEntry<T>>,
}

/// 生产环境的使用凭证（russh 连接）。
pub type SharedConnUse = ConnUse<SharedTransport>;

impl<T: Transport> ConnUse<T> {
    /// 占住一条连接（调用方负责确认它仍可用）。
    fn hold(entry: &Arc<ConnEntry<T>>) -> Self {
        entry.transport.conn_refs().fetch_add(1, Ordering::AcqRel);
        entry.meta.lock().last_used = Instant::now();
        Self {
            entry: Arc::clone(entry),
        }
    }

    /// 传输层是否已被对端关闭。
    pub fn is_closed(&self) -> bool {
        self.entry.transport.is_closed()
    }
}

impl ConnUse<SharedTransport> {
    /// 这条连接的共享部件（在其上开 PTY 通道等）。开出的通道自行持有连接计数。
    pub fn transport(&self) -> SharedTransport {
        clone_transport(&self.entry.transport)
    }
}

impl<T: Transport> Drop for ConnUse<T> {
    fn drop(&mut self) {
        if drop_ref(&self.entry.meta, self.entry.transport.conn_refs()) {
            log::info!(
                "[mcp] 在途调用已结束，断开移出的缓存连接：{}",
                self.entry.label()
            );
            self.entry.transport.disconnect();
        }
    }
}

/// 断开传输层（后台执行）。
///
/// 调用点可能是同步上下文或 Drop（没有 tokio 运行时上下文），不能用
/// `tokio::spawn`（会 panic）；`tauri::async_runtime::spawn` 内部会先进入运行时。
fn disconnect_async(transport: SharedTransport) {
    tauri::async_runtime::spawn(async move {
        match tokio::time::timeout(
            CLOSE_TIMEOUT,
            transport
                .handle
                .disconnect(Disconnect::ByApplication, "bye", "en"),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => log::warn!("[mcp] 断开缓存连接失败（忽略）: {}", e),
            Err(_) => log::warn!("断开缓存连接超时，放弃等待（连接由 handle 释放兜底）"),
        }
    });
}

// ===========================================================================
// 缓存
// ===========================================================================

/// 连接缓存：按会话配置 id 各存一条。
pub struct Cache<T: Transport> {
    /// 会话配置 id -> 已认证连接。
    conns: parking_lot::Mutex<HashMap<String, Arc<ConnEntry<T>>>>,
    /// 各会话配置的建连串行锁。
    ///
    /// 建连可能要等用户在弹窗里输入动态口令（最长 120 秒），必须串行化：否则并发
    /// 的首次调用会各自发起认证、弹出多个验证码窗口。锁只护「建连」这一段。
    connect_locks: parking_lot::Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    /// 「连接保持」时长（分钟）。0 = 不保持：命令执行完就断开，下次重新握手认证。
    keep_minutes: AtomicU32,
    /// 缓存被「整体清理」过的代数（[`Self::release`] / [`Self::retain_only`] /
    /// [`Self::drain`] 每次递增）。
    ///
    /// 建连可能要等用户输入验证码，期间服务可能已停止、机器可能已被移出授权集合。
    /// 建连开始前记下代数，结束后不一致就说明中途被清理过：这条连接只服务当前
    /// 这次调用，不进缓存——否则服务停止后会残留一条没人回收的已认证连接。
    epoch: AtomicU64,
}

impl<T: Transport> Cache<T> {
    fn new(keep_minutes: u32) -> Self {
        Self {
            conns: parking_lot::Mutex::new(HashMap::new()),
            connect_locks: parking_lot::Mutex::new(HashMap::new()),
            keep_minutes: AtomicU32::new(keep_minutes),
            epoch: AtomicU64::new(0),
        }
    }

    /// 「连接保持」时长（分钟）。0 = 不保持。
    pub fn keep_minutes(&self) -> u32 {
        self.keep_minutes.load(Ordering::Relaxed)
    }

    /// 设置「连接保持」时长（分钟，钳制到 [`MAX_KEEP_MINUTES`]）。立即生效：回收
    /// 任务每一轮、每次命令执行完都重新读取。0 = 不保持。
    pub fn set_keep_minutes(&self, minutes: u32) {
        self.keep_minutes
            .store(minutes.min(MAX_KEEP_MINUTES), Ordering::Relaxed);
    }

    /// 「连接保持」时长。
    pub fn keep_duration(&self) -> Duration {
        Duration::from_secs(u64::from(self.keep_minutes()) * 60)
    }

    /// 缓存里的连接条数。
    pub fn len(&self) -> usize {
        self.conns.lock().len()
    }

    /// 缓存里是否没有连接。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 从缓存取一条可用连接；没有、已移出、已被对端关闭，或对应当前配置 / 凭据的
    /// 那条不在缓存里时返回 `None`。
    fn lookup(&self, owner: Owner, config: &Session, cred_tag: Option<&str>) -> Option<ConnUse<T>> {
        let conns = self.conns.lock();
        conns
            .get(&config.id)
            .filter(|entry| {
                let meta = entry.meta.lock();
                !meta.retired && meta.matches(owner, config, cred_tag)
            })
            .filter(|entry| !entry.transport.is_closed())
            .map(ConnUse::hold)
    }

    /// 取 `config` 对应的已认证连接：优先复用缓存；没有、已失效，或配置 / 凭据
    /// 变了就建连（建连按会话配置串行，只弹一次验证码）。
    ///
    /// `cred_tag` 是当前凭据指纹：给出时缓存连接必须与之一致才算同一条。
    /// `resolve` 与 `connect` 只在确实需要新建连接时才调用。
    pub async fn acquire<C, CFut>(
        &self,
        config: &Session,
        owner: Owner,
        cred_tag: Option<&str>,
        resolve: impl FnOnce() -> AppResult<(AuthMethod, String)>,
        connect: C,
    ) -> AppResult<ConnUse<T>>
    where
        C: FnOnce(AuthMethod) -> CFut,
        CFut: Future<Output = AppResult<Arc<T>>>,
    {
        if let Some(usage) = self.lookup(owner, config, cred_tag) {
            return Ok(usage);
        }
        let lock = {
            let mut locks = self.connect_locks.lock();
            Arc::clone(locks.entry(config.id.clone()).or_default())
        };
        let _serial = lock.lock().await;
        // 排队期间前面的调用可能已经建好同一条连接。
        if let Some(usage) = self.lookup(owner, config, cred_tag) {
            return Ok(usage);
        }
        // 同一配置 id 下缓存的是「旧配置 / 旧凭据 / 已失效」的那条：不再对应当前
        // 配置，先移出（仍有在途调用则等它们结束才断）。
        self.remove_where("配置或凭据已变更", |entry| {
            entry.meta.lock().config_id == config.id
        });
        let epoch = self.epoch.load(Ordering::Acquire);

        let (auth, tag) = resolve()?;
        let transport = connect(auth).await?;
        log::info!(
            "[mcp] 已连接 {}@{}:{}，缓存复用（{}）",
            config.username,
            config.host,
            config.port,
            match owner {
                Owner::Exec => "exec",
                Owner::Bastion => "堡垒机基础连接",
            }
        );
        let entry = Arc::new(ConnEntry {
            meta: parking_lot::Mutex::new(ConnMeta {
                owner,
                config_id: config.id.clone(),
                host: config.host.clone(),
                port: config.port,
                username: config.username.clone(),
                cred_tag: tag,
                last_used: Instant::now(),
                retired: false,
            }),
            transport,
        });
        let usage = ConnUse::hold(&entry);
        // 核对代数与登记进表在同一把缓存表锁内完成，和整体清理互斥。
        let cached = {
            let mut conns = self.conns.lock();
            if self.epoch.load(Ordering::Acquire) == epoch {
                conns.insert(config.id.clone(), Arc::clone(&entry));
                true
            } else {
                false
            }
        };
        if !cached {
            log::info!(
                "[mcp] 缓存在建连期间被清理，这条连接只服务当前调用、不进缓存：{}",
                entry.label()
            );
            entry.retire();
        }
        Ok(usage)
    }

    /// 把满足条件的连接移出缓存（同步：不等待断开完成）。
    ///
    /// `pred` 在持有缓存表锁期间被调用，可以同时看身份与连接计数。
    fn remove_where(&self, why: &str, pred: impl Fn(&Arc<ConnEntry<T>>) -> bool) {
        let removed = {
            let mut conns = self.conns.lock();
            let ids: Vec<String> = conns
                .iter()
                .filter(|(_, entry)| pred(entry))
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter()
                .filter_map(|id| conns.remove(id))
                .collect::<Vec<_>>()
        };
        for entry in &removed {
            log::info!("[mcp] 移出缓存连接（{}）：{}", why, entry.label());
        }
        for entry in removed {
            entry.retire();
        }
    }

    /// 同 [`Self::remove_where`]，并递增代数：此后才建好的连接不再进缓存（见
    /// [`Self::epoch`]）。用于「授权范围变了 / 服务停止」这类整体清理。
    fn clear_where(&self, why: &str, pred: impl Fn(&Arc<ConnEntry<T>>) -> bool) {
        self.remove_where(why, pred);
        self.epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// 把指定的那条连接移出缓存——仅当缓存里登记的正是它（并发重建后缓存里可能
    /// 已经是另一条新连接，不能误伤）。
    fn evict(&self, entry: &Arc<ConnEntry<T>>) {
        let id = entry.meta.lock().config_id.clone();
        let removed = {
            let mut conns = self.conns.lock();
            match conns.get(&id) {
                Some(current) if Arc::ptr_eq(current, entry) => conns.remove(&id),
                _ => None,
            }
        };
        if let Some(entry) = removed {
            entry.retire();
        }
    }

    /// 把会话配置 `config_id` 的缓存连接移出（换绑、连接失效后重建等场景）。
    pub fn release(&self, config_id: &str) {
        self.clear_where("不再使用", |entry| {
            entry.meta.lock().config_id == config_id
        });
    }

    /// 多机模式热切换：只保留 `ids` 里的机器的连接，其余立即移出。
    pub fn retain_only(&self, ids: &[String]) {
        self.clear_where("已移出授权集合", |entry| {
            let meta = entry.meta.lock();
            meta.owner == Owner::Exec && !ids.iter().any(|id| id == &meta.config_id)
        });
    }

    /// 移出归属为 `owner` 且已空闲满 `keep` 的连接（回收任务每轮调用）。
    ///
    /// 正在使用（有在途命令、或还挂着堡垒机目标会话）的连接不算空闲：命令执行
    /// 期间，连接不该因为「保持时长比命令耗时短」被回收。
    pub fn release_idle(&self, keep: Duration, owner: Owner) {
        let now = Instant::now();
        self.remove_where("空闲超过保持时长", |entry| {
            let meta = entry.meta.lock();
            meta.owner == owner
                && meta.is_idle_for(now, keep)
                // 缓存自身占 1 个计数：大于 1 说明还有使用方。
                && entry.transport.conn_refs().load(Ordering::Acquire) <= 1
        });
    }

    /// 把 `config_id` 的空闲计时起点重置为此刻。
    pub fn touch(&self, config_id: &str) {
        let conns = self.conns.lock();
        if let Some(entry) = conns.get(config_id) {
            entry.meta.lock().last_used = Instant::now();
        }
    }

    /// 全部缓存连接立即移出（服务停止；在途调用结束后才真正断开）。
    pub fn drain(&self) {
        self.clear_where("服务停止", |_| true);
    }
}

/// 全局连接缓存（SSH MCP 各模式共用；服务停止时 [`drain`] 清空）。
static CACHE: Lazy<Cache<SharedTransport>> = Lazy::new(|| Cache::new(DEFAULT_KEEP_MINUTES));

/// 按 `config` 建立一条已认证连接，包成缓存的传输层。
async fn connect_shared(
    state: &AppState,
    config: &Session,
    auth: AuthMethod,
) -> AppResult<Arc<SharedTransport>> {
    let handle = client::connect_direct(
        &config.host,
        config.port,
        &config.username,
        &config.id,
        auth,
        state.clone(),
    )
    .await?;
    Ok(Arc::new(SharedTransport {
        handle: Arc::new(handle),
        session_config_id: config.id.clone(),
        app: state.app.clone(),
        // 断开原因注册表的键：本模块没有终端 reader 那样的消费点，传空串 = 不记录
        // ——否则每条缓存连接断开都写入一条永不被 remove 的条目。
        disconnect_key: String::new(),
        disconnect_reasons: state.ssh_disconnect_reasons.clone(),
        // 缓存自身占 1 个引用：使用方归还计数时不会把传输层断掉，只有本模块
        // 显式移出（空闲回收 / 热切换 / 停止服务）才会归零并断开。
        conn_refs: Arc::new(AtomicUsize::new(1)),
    }))
}

// ===========================================================================
// 对外接口（生产环境：russh 连接 + 全局缓存）
// ===========================================================================

/// 「连接保持」时长（分钟）。0 = 不保持。
pub fn keep_minutes() -> u32 {
    CACHE.keep_minutes()
}

/// 设置「连接保持」时长（分钟，钳制到 [`MAX_KEEP_MINUTES`]）。立即生效，无需
/// 重启。0 = 不保持。
pub fn set_keep_minutes(minutes: u32) {
    CACHE.set_keep_minutes(minutes);
}

/// 「连接保持」时长。
pub fn keep_duration() -> Duration {
    CACHE.keep_duration()
}

/// 堡垒机模式：取堡垒机配置 `config` 的「基础连接」（已完成认证、不带 channel）。
///
/// 复用路径不触发认证，因此不会弹 MFA；只有首次（或连接被堡垒机回收后重建）才
/// 需要用户输入一次动态口令。并发请求在这里排队，只弹一次验证码。
///
/// 沿用堡垒机模式原有的语义：只按配置（地址、账号）认连接，不比对凭据；
/// `resolve_auth` 只在确实需要新建连接时才调用。
pub async fn acquire_bastion<F>(
    state: &AppState,
    config: &Session,
    resolve_auth: F,
) -> AppResult<SharedConnUse>
where
    F: FnOnce() -> AppResult<AuthMethod> + Send,
{
    CACHE
        .acquire(
            config,
            Owner::Bastion,
            None,
            move || {
                let auth = resolve_auth()?;
                let tag = credential_tag(&auth)?;
                Ok((auth, tag))
            },
            |auth| connect_shared(state, config, auth),
        )
        .await
}

/// 把会话配置 `config_id` 的缓存连接移出（换绑、连接失效后重建等场景）。
pub fn release(config_id: &str) {
    CACHE.release(config_id);
}

/// 多机模式热切换：只保留 `ids` 里的机器的连接，其余立即移出。
pub fn retain_only(ids: &[String]) {
    CACHE.retain_only(ids);
}

/// 移出归属为 `owner` 且已空闲满「连接保持」时长的连接（回收任务每轮调用）。
pub fn release_idle(keep: Duration, owner: Owner) {
    CACHE.release_idle(keep, owner);
}

/// 把 `config_id` 的空闲计时起点重置为此刻。
pub fn touch(config_id: &str) {
    CACHE.touch(config_id);
}

/// 服务停止：全部缓存连接立即移出（在途调用结束后才真正断开）。
pub fn drain() {
    CACHE.drain();
}

/// 「会话配置 / 多机」模式的 `exec_ssh`：在 `config` 对应服务器的已认证连接上执行
/// 一条命令（非交互），返回标准输出与标准错误的合并文本（去 ANSI、超限截断）。
///
/// `resolve_credential` 解析当前凭据并给出凭据指纹，每次调用、每次重试都会调用。
/// 这保持了与「逐次新建连接」时一致的两个前提——保险库上锁时不能执行；改了
/// 密码 / 密钥后按新凭据重新认证。连接能复用时，解析结果只用于指纹比对。
///
/// 其余行为（缓存、重试与兜底）见本模块的 `exec_cached`。
pub async fn exec<F>(
    state: &AppState,
    config: &Session,
    resolve_credential: F,
    command: &str,
    timeout: Duration,
) -> AppResult<String>
where
    F: Fn() -> AppResult<(AuthMethod, String)>,
{
    exec_cached(
        &CACHE,
        config,
        resolve_credential,
        |auth| connect_shared(state, config, auth),
        command,
        timeout,
    )
    .await
}

/// `exec_ssh` 的实现：在 `cache` 里 `config` 对应的连接上执行 `command`。
///
/// - 每条命令都在新开的 exec 通道里执行：没有 PTY、不保留 shell 状态，命令之间
///   互不影响，可以并发。
/// - 整体超时 `timeout` 与逐次新建连接时一致（含建连与等待验证码）。缓存连接
///   失效时的那一次重试重新计时：判定失效本身最长要等 20 秒，不应占用命令自己的
///   执行时间。
/// - 「连接保持」为 0 时，命令执行完就把这条连接移出缓存（用完即断）。
/// - 服务端拒绝在缓存连接上再开通道时，改用一条一次性的专用连接执行。
///
/// # 重试边界
/// 缓存里的连接可能已被对端回收或网络中断（半开连接要等保活超时才会被
/// `is_closed` 发现）。只有**命令还没发出**就失败、且判定连接已不可用时，才移出
/// 这条连接、换新连接重试一次；命令一旦发出，无论结果如何都不会重发——非幂等
/// 命令被执行两次是无法挽回的。
async fn exec_cached<T, F, C, CFut>(
    cache: &Cache<T>,
    config: &Session,
    resolve_credential: F,
    connect: C,
    command: &str,
    timeout: Duration,
) -> AppResult<String>
where
    T: Transport,
    F: Fn() -> AppResult<(AuthMethod, String)>,
    C: Fn(AuthMethod) -> CFut,
    CFut: Future<Output = AppResult<Arc<T>>>,
{
    let mut deadline = tokio::time::Instant::now() + timeout;
    let mut rebuilt = false;
    loop {
        let (auth, cred_tag) = resolve_credential()?;
        let tag = cred_tag.clone();
        let usage = match tokio::time::timeout_at(
            deadline,
            cache.acquire(
                config,
                Owner::Exec,
                Some(&cred_tag),
                move || Ok((auth, tag)),
                &connect,
            ),
        )
        .await
        {
            Ok(Ok(usage)) => usage,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(exec_timeout(timeout)),
        };

        let outcome = usage.entry.transport.exec(command, deadline, timeout).await;
        match outcome {
            // 命令还没发出、连接已不可用：这条缓存连接作废。还没重建过就换一条新
            // 连接重来一次（命令已经发出过的情况绝不会走到这里，见 exec_on）。
            ExecOutcome::NotSent { dead: true, err } if !rebuilt => {
                rebuilt = true;
                log::info!("[mcp] 缓存连接已失效，重新建立后重试：{}", err);
                cache.evict(&usage.entry);
                // 重来这一次重新计时（见函数说明）。
                deadline = tokio::time::Instant::now() + timeout;
                continue;
            }
            outcome => {
                // 命令还没发出就判定连接已失效（重试之后仍然如此）、或对端已经
                // 关闭：这样的连接不留在缓存里。
                let unsalvageable = matches!(outcome, ExecOutcome::NotSent { dead: true, .. });
                if unsalvageable || usage.is_closed() {
                    cache.evict(&usage.entry);
                }
                // 「连接保持」为 0：不保持，用完即断（下次重新握手认证）。
                if cache.keep_minutes() == 0 {
                    cache.evict(&usage.entry);
                }
                match outcome {
                    ExecOutcome::Done(res) => return res,
                    ExecOutcome::Refused(err) => {
                        // 兜底用的是另一条一次性的连接，不再占用缓存里的这条。
                        drop(usage);
                        log::info!(
                            "[mcp] 服务端拒绝在缓存连接上再开通道，改用一次性专用连接执行：{}",
                            err
                        );
                        return exec_dedicated(
                            &resolve_credential,
                            &connect,
                            command,
                            deadline,
                            timeout,
                        )
                        .await;
                    }
                    ExecOutcome::NotSent { err, .. } => return Err(err),
                }
            }
        }
    }
}

/// 服务端拒绝在缓存连接上再开通道（多见于并发会话数达到服务端上限）时的兜底：
/// 另建一条**一次性的**专用连接执行这条命令，用完即断——即引入连接缓存之前的
/// 行为，保证并发再多也不会因为复用而执行不了。
async fn exec_dedicated<T, F, C, CFut>(
    resolve_credential: &F,
    connect: &C,
    command: &str,
    deadline: tokio::time::Instant,
    timeout: Duration,
) -> AppResult<String>
where
    T: Transport,
    F: Fn() -> AppResult<(AuthMethod, String)>,
    C: Fn(AuthMethod) -> CFut,
    CFut: Future<Output = AppResult<Arc<T>>>,
{
    let (auth, _tag) = resolve_credential()?;
    let transport = match tokio::time::timeout_at(deadline, connect(auth)).await {
        Ok(Ok(transport)) => transport,
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err(exec_timeout(timeout)),
    };
    let outcome = transport.exec(command, deadline, timeout).await;
    transport.disconnect();
    match outcome {
        ExecOutcome::Done(res) => res,
        ExecOutcome::Refused(err) | ExecOutcome::NotSent { err, .. } => Err(err),
    }
}

// ===========================================================================
// 在一条连接上执行
// ===========================================================================

/// 在一条已认证连接上执行一条命令的结果分类（由本模块的 `exec_on` 产出）。
///
/// 作为 [`Transport::exec`] 的返回类型对外公开；只有本模块据此决定重试与兜底。
#[derive(Debug)]
pub enum ExecOutcome {
    /// 命令已发出并等到结束（或等到整体超时）。**不得重发。**
    Done(AppResult<String>),
    /// 命令还没发出就失败。
    NotSent {
        /// 连接是否已不可用：true 时调用方应移出这条缓存连接、换新连接重试。
        dead: bool,
        err: AppError,
    },
    /// 命令还没发出，服务端就明确拒绝了开通道（连接本身是好的）。
    Refused(AppError),
}

/// 整体超时的错误（文案与逐次新建连接时一致）。
fn exec_timeout(timeout: Duration) -> AppError {
    AppError::Ssh(format!("exec_ssh 执行超时（{}s）", timeout.as_secs()))
}

/// 在 `handle` 这条已认证连接上新开 exec 通道执行 `command`，收集输出后**显式关闭
/// 通道**。`deadline` 是整体超时时刻，`timeout` 只用于超时文案。
///
/// 与连接类型无关（`H` 是客户端 Handler），便于用回环服务端做协议级测试。
async fn exec_on<H: russh::client::Handler>(
    handle: &Handle<H>,
    command: &str,
    deadline: tokio::time::Instant,
    timeout: Duration,
) -> ExecOutcome {
    let mut channel = {
        let open = tokio::time::timeout(CHANNEL_OPEN_TIMEOUT, handle.channel_open_session());
        match tokio::time::timeout_at(deadline, open).await {
            Ok(Ok(Ok(channel))) => channel,
            // 服务端明确拒绝（常见原因是并发通道数达到上限）：连接本身是好的。
            Ok(Ok(Err(e @ russh::Error::ChannelOpenFailure(_)))) => {
                return ExecOutcome::Refused(AppError::Ssh(format!("打开 channel 失败: {}", e)));
            }
            // 传输层已关闭（对端断开 / 发送端已失效）。
            Ok(Ok(Err(e))) => {
                return ExecOutcome::NotSent {
                    dead: true,
                    err: AppError::Ssh(format!("打开 channel 失败: {}", e)),
                };
            }
            // 等不到开通道的回复：连接半开（对端静默掉线）。
            Ok(Err(_)) => {
                return ExecOutcome::NotSent {
                    dead: true,
                    err: AppError::Ssh(format!(
                        "打开 channel 超时（{} 秒），连接可能已被对端回收",
                        CHANNEL_OPEN_TIMEOUT.as_secs()
                    )),
                };
            }
            // 整体超时先到：不能据此判定连接已失效。
            Err(_) => {
                return ExecOutcome::NotSent {
                    dead: false,
                    err: exec_timeout(timeout),
                };
            }
        }
    };

    // 从这里起命令视为可能已发出：之后无论成败都只回报结果，绝不重发。
    if let Err(e) = channel.exec(false, command).await {
        close_channel(&mut channel).await;
        return ExecOutcome::NotSent {
            dead: true,
            err: AppError::Ssh(format!("exec 失败: {}", e)),
        };
    }

    let collected = tokio::time::timeout_at(
        deadline,
        crate::ai::tools::collect_exec_output(&mut channel),
    )
    .await;
    close_channel(&mut channel).await;
    match collected {
        Ok(out) => ExecOutcome::Done(Ok(crate::ai::tools::render_exec_output(out))),
        Err(_) => ExecOutcome::Done(Err(exec_timeout(timeout))),
    }
}

/// 显式关闭 exec 通道。
///
/// 连接是复用的，不能像逐次新建连接时那样靠断开整条连接收尾：不关的话服务端的
/// 会话会一直挂着（占 `MaxSessions` 名额），超时的命令也会继续占着通道。先 EOF 再
/// close：还在读 stdin 的命令（如漏了参数的 `cat` / `read`）能立刻退出。
async fn close_channel(channel: &mut russh::Channel<russh::client::Msg>) {
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, async {
        channel.eof().await?;
        channel.close().await
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh::server::Server as _;
    use std::net::SocketAddr;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex as StdMutex;

    /// 测试里单条命令的整体超时。
    const TIMEOUT: Duration = Duration::from_secs(10);

    type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

    // =========================================================================
    // 身份 / 空闲 / 凭据指纹 / 连接计数（纯逻辑）
    // =========================================================================

    /// 构造一份 SSH 会话配置（只有连接身份相关的字段有意义）。
    fn session(id: &str, host: &str, port: u16, username: &str) -> Session {
        Session {
            id: id.into(),
            name: id.into(),
            group_id: None,
            host: host.into(),
            port,
            username: username.into(),
            auth_type: crate::storage::sessions_repo::AuthType::Password,
            credential_id: None,
            key_path: None,
            jump_session_id: None,
            startup_script: None,
            tags: None,
            color: None,
            sort_order: 0,
            created_at: String::new(),
            updated_at: String::new(),
            protocol: "ssh".into(),
            space_id: "local".into(),
        }
    }

    /// 按 `config` 建一条缓存连接的身份（凭据指纹为 `cred_tag`）。
    fn meta(owner: Owner, config: &Session, cred_tag: &str, last_used: Instant) -> ConnMeta {
        ConnMeta {
            owner,
            config_id: config.id.clone(),
            host: config.host.clone(),
            port: config.port,
            username: config.username.clone(),
            cred_tag: cred_tag.into(),
            last_used,
            retired: false,
        }
    }

    /// 用户改了地址 / 端口 / 账号 / 密码，或换了归属，缓存里的连接都不再是
    /// 「当前配置对应的那条」——必须重建，不能继续拿旧连接执行。
    #[test]
    fn cached_conn_matches_only_when_identity_is_unchanged() {
        let config = session("s1", "10.0.0.1", 22, "tom");
        let cached = meta(Owner::Exec, &config, "password:aa", Instant::now());
        assert!(cached.matches(Owner::Exec, &config, Some("password:aa")));
        // 不比对凭据时只看配置（堡垒机基础连接的语义）。
        assert!(cached.matches(Owner::Exec, &config, None));

        let moved = session("s1", "10.0.0.2", 22, "tom");
        assert!(!cached.matches(Owner::Exec, &moved, Some("password:aa")));
        let other_user = session("s1", "10.0.0.1", 2222, "jerry");
        assert!(!cached.matches(Owner::Exec, &other_user, Some("password:aa")));
        assert!(!cached.matches(Owner::Exec, &config, Some("password:bb")));
        assert!(!cached.matches(Owner::Bastion, &config, None));
        // 配置 id 不同：另一份会话配置，即使地址账号完全相同也不是同一条。
        let other_config = session("s2", "10.0.0.1", 22, "tom");
        assert!(!cached.matches(Owner::Exec, &other_config, Some("password:aa")));
    }

    #[test]
    fn cached_conn_is_idle_after_the_keep_duration() {
        let config = session("s1", "10.0.0.1", 22, "tom");
        let used_at = Instant::now();
        let cached = meta(Owner::Exec, &config, "password:aa", used_at);
        let keep = Duration::from_secs(30 * 60);

        assert!(!cached.is_idle_for(used_at, keep));
        assert!(!cached.is_idle_for(used_at + keep - Duration::from_secs(1), keep));
        assert!(cached.is_idle_for(used_at + keep, keep));

        // 0 = 不保持：任何时刻都算空闲。
        assert!(cached.is_idle_for(used_at, Duration::ZERO));
    }

    #[test]
    fn credential_tag_tracks_password_changes_without_exposing_it() {
        let first = credential_tag(&AuthMethod::password("secret-a".into())).unwrap();
        assert_eq!(
            first,
            credential_tag(&AuthMethod::password("secret-a".into())).unwrap(),
            "密码没变，指纹必须稳定"
        );
        assert_ne!(
            first,
            credential_tag(&AuthMethod::password("secret-b".into())).unwrap(),
            "密码变了，指纹必须不同"
        );
        assert!(!first.contains("secret-a"), "指纹里不能出现明文密码");
    }

    #[test]
    fn keep_minutes_are_clamped_to_the_maximum() {
        let cache = Cache::<FakeTransport>::new(30);
        cache.set_keep_minutes(u32::MAX);
        assert_eq!(cache.keep_minutes(), MAX_KEEP_MINUTES);
    }

    // 连接计数：连接被移出缓存后，无论使用方的先后顺序如何，**恰好有一方**
    // 负责断开传输层。多断会掐断在途调用，少断则连接泄漏。

    #[test]
    fn retiring_an_unused_connection_disconnects_it_exactly_once() {
        let config = session("s1", "10.0.0.1", 22, "tom");
        let meta =
            parking_lot::Mutex::new(meta(Owner::Exec, &config, "password:aa", Instant::now()));
        // 缓存自身占 1 个计数。
        let refs = AtomicUsize::new(1);

        // 没有使用方时移出缓存：由移出的一方立即断开。
        assert!(retire_ref(&meta, &refs));
        assert_eq!(refs.load(Ordering::SeqCst), 0);

        // 重复移出不会再减计数（无符号计数下溢后会变成天文数字）。
        assert!(!retire_ref(&meta, &refs));
        assert_eq!(refs.load(Ordering::SeqCst), 0, "重复移出不得再次归还计数");
    }

    #[test]
    fn last_in_flight_call_disconnects_a_retired_connection() {
        let config = session("s1", "10.0.0.1", 22, "tom");
        let meta =
            parking_lot::Mutex::new(meta(Owner::Exec, &config, "password:aa", Instant::now()));
        let refs = AtomicUsize::new(1);
        // 一个在途调用占住连接。
        refs.fetch_add(1, Ordering::SeqCst);

        // 热切换 / 空闲回收把它移出缓存：仍有在途调用，不能断。
        assert!(!retire_ref(&meta, &refs));
        assert_eq!(refs.load(Ordering::SeqCst), 1);

        // 在途调用结束：它是最后一个使用方，由它断开。
        assert!(drop_ref(&meta, &refs));
        assert_eq!(refs.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn leaving_a_cached_connection_never_disconnects_it() {
        let config = session("s1", "10.0.0.1", 22, "tom");
        let meta =
            parking_lot::Mutex::new(meta(Owner::Exec, &config, "password:aa", Instant::now()));
        let refs = AtomicUsize::new(1);
        refs.fetch_add(1, Ordering::SeqCst);

        // 命令执行完、连接仍在缓存里：只归还计数，传输层留给后续调用。
        assert!(!drop_ref(&meta, &refs));
        assert_eq!(refs.load(Ordering::SeqCst), 1);

        // 之后连接被移出缓存：只剩缓存自己那一个计数，由移出的一方断开。
        assert!(retire_ref(&meta, &refs));
        assert_eq!(refs.load(Ordering::SeqCst), 0);
    }

    // =========================================================================
    // 协议级：本地回环的 russh 服务端
    // =========================================================================

    /// 回环服务端观察到的状态（跨连接共享，测试据此断言）。
    #[derive(Default)]
    struct Observed {
        /// 握手次数。
        connections: AtomicUsize,
        /// 当前仍开着的通道数。
        open_channels: AtomicUsize,
        /// 收到过的 CHANNEL_CLOSE 数。
        closed_channels: AtomicUsize,
        /// 拒绝开通道的连接序号（0 = 不拒绝）：模拟「这一条连接上的并发会话数达到
        /// 服务端上限」。上限按连接计，别的连接不受影响。
        refuse_on: AtomicUsize,
        /// 收到过 "crash" 命令的次数（验证「命令不会被重发」）。
        crash_execs: AtomicUsize,
    }

    struct TestServer(Arc<Observed>);

    impl russh::server::Server for TestServer {
        type Handler = TestSession;

        fn new_client(&mut self, _addr: Option<SocketAddr>) -> TestSession {
            let index = self.0.connections.fetch_add(1, Ordering::SeqCst) + 1;
            TestSession(Arc::clone(&self.0), index)
        }
    }

    /// 一个客户端连接（.0 = 共享的观测状态，.1 = 连接序号，从 1 起）。
    struct TestSession(Arc<Observed>, usize);

    #[async_trait::async_trait]
    impl russh::server::Handler for TestSession {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            _user: &str,
            _password: &str,
        ) -> Result<russh::server::Auth, Self::Error> {
            Ok(russh::server::Auth::Accept)
        }

        async fn channel_open_session(
            &mut self,
            _channel: russh::Channel<russh::server::Msg>,
            _session: &mut russh::server::Session,
        ) -> Result<bool, Self::Error> {
            if self.0.refuse_on.load(Ordering::SeqCst) == self.1 {
                return Ok(false);
            }
            self.0.open_channels.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }

        /// 客户端发来 CHANNEL_CLOSE 时被调用。
        async fn channel_close(
            &mut self,
            _channel: russh::ChannelId,
            _session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            self.0.open_channels.fetch_sub(1, Ordering::SeqCst);
            self.0.closed_channels.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            data: &[u8],
            session: &mut russh::server::Session,
        ) -> Result<(), Self::Error> {
            let command = String::from_utf8_lossy(data);
            let (status, out) = match command.as_ref() {
                // 不回应、不关闭：模拟一条不结束的命令。
                "hang" => return Ok(()),
                // 收到即断开整条连接。
                "bye" => {
                    session.disconnect(Disconnect::ByApplication, "bye", "en");
                    return Ok(());
                }
                // 记下「这条命令被执行过」，随即断开整条连接（模拟命令发出后连接中断）。
                "crash" => {
                    self.0.crash_execs.fetch_add(1, Ordering::SeqCst);
                    session.disconnect(Disconnect::ByApplication, "crash", "en");
                    return Ok(());
                }
                "false" => (1, String::new()),
                other => (0, format!("{other}\n")),
            };
            // 输出 → 退出码 → EOF。刻意**不**主动关闭通道：「客户端是否显式关闭
            // 通道」才能被下面的计数观测到。
            session.data(channel, out.into());
            session.exit_status_request(channel, status);
            session.eof(channel);
            Ok(())
        }
    }

    /// 测试用客户端：接受任意主机公钥。
    struct TestClient;

    #[async_trait::async_trait]
    impl russh::client::Handler for TestClient {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self,
            _key: &russh::keys::key::PublicKey,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    /// 在 127.0.0.1 的随机端口起一个回环 SSH 服务端，返回地址。
    async fn start_server(observed: Arc<Observed>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut config = russh::server::Config {
            inactivity_timeout: None,
            auth_rejection_time: Duration::from_secs(1),
            ..Default::default()
        };
        config
            .keys
            .push(russh::keys::key::KeyPair::generate_ed25519().unwrap());
        let config = Arc::new(config);
        // 持续接受连接：同一个测试里可能建多条（重连、专用连接、另一台机器）。
        // 每条连接各跑一个任务，互不阻塞。
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let session = TestServer(Arc::clone(&observed)).new_client(socket.peer_addr().ok());
                let config = Arc::clone(&config);
                tokio::spawn(async move {
                    let _ = russh::server::run_stream(config, socket, session).await;
                });
            }
        });
        addr
    }

    /// 连上回环服务端并完成密码认证，得到一条已认证的连接。
    async fn connect(addr: SocketAddr) -> russh::client::Handle<TestClient> {
        let config = russh::client::Config {
            inactivity_timeout: None,
            ..Default::default()
        };
        let mut handle = russh::client::connect(Arc::new(config), addr, TestClient)
            .await
            .unwrap();
        assert!(
            handle.authenticate_password("user", "pw").await.unwrap(),
            "回环服务端应接受密码认证"
        );
        handle
    }

    fn deadline_after(d: Duration) -> tokio::time::Instant {
        tokio::time::Instant::now() + d
    }

    /// 在 `handle` 上执行一条命令。
    async fn run_on(handle: &russh::client::Handle<TestClient>, command: &str) -> ExecOutcome {
        exec_on(handle, command, deadline_after(TIMEOUT), TIMEOUT).await
    }

    /// 轮询直到条件成立（最多 5 秒，超时即判定测试失败）。
    async fn wait_until(mut cond: impl FnMut() -> bool) {
        let deadline = deadline_after(Duration::from_secs(5));
        while !cond() {
            assert!(tokio::time::Instant::now() < deadline, "等待条件成立超时");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 同一条已认证连接上连续执行多条命令：各拿各的输出与退出码；每条命令结束后
    /// 通道都被显式关闭（服务端的通道数回到 0，不占 MaxSessions 名额）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sequential_execs_share_one_connection_and_close_their_channels() {
        let observed = Arc::new(Observed::default());
        let addr = start_server(Arc::clone(&observed)).await;
        let handle = connect(addr).await;

        let ExecOutcome::Done(Ok(text)) = run_on(&handle, "echo hi").await else {
            panic!("第一条命令应成功");
        };
        assert_eq!(text, "echo hi\n");
        let ExecOutcome::Done(Ok(text)) = run_on(&handle, "false").await else {
            panic!("第二条命令应返回退出码");
        };
        assert_eq!(text, "\n[exit: 1]");

        assert_eq!(
            observed.connections.load(Ordering::SeqCst),
            1,
            "两条命令只应握手一次"
        );
        wait_until(|| observed.open_channels.load(Ordering::SeqCst) == 0).await;
        assert_eq!(observed.closed_channels.load(Ordering::SeqCst), 2);
    }

    /// 并发的多条命令在同一条连接上各开各的通道，互不串扰。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_execs_share_one_connection() {
        let observed = Arc::new(Observed::default());
        let addr = start_server(Arc::clone(&observed)).await;
        let handle = Arc::new(connect(addr).await);

        let mut tasks = Vec::new();
        for _ in 0..4 {
            let handle = Arc::clone(&handle);
            tasks.push(tokio::spawn(
                async move { run_on(&handle, "echo hi").await },
            ));
        }
        for task in tasks {
            let ExecOutcome::Done(Ok(text)) = task.await.unwrap() else {
                panic!("并发命令应全部成功");
            };
            assert_eq!(text, "echo hi\n");
        }

        assert_eq!(
            observed.connections.load(Ordering::SeqCst),
            1,
            "并发命令只应握手一次"
        );
        wait_until(|| observed.open_channels.load(Ordering::SeqCst) == 0).await;
    }

    /// 命令超时：只关闭这条通道，连接保持可用——下一条命令照常执行。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timed_out_exec_closes_its_channel_and_keeps_the_connection() {
        let observed = Arc::new(Observed::default());
        let addr = start_server(Arc::clone(&observed)).await;
        let handle = connect(addr).await;

        let outcome = exec_on(
            &handle,
            "hang",
            deadline_after(Duration::from_millis(300)),
            Duration::from_millis(300),
        )
        .await;
        let ExecOutcome::Done(Err(e)) = outcome else {
            panic!("超时属于「命令已发出之后」的失败，不得重发：{outcome:?}");
        };
        assert!(e.to_string().contains("超时"), "{e}");

        wait_until(|| observed.open_channels.load(Ordering::SeqCst) == 0).await;
        let ExecOutcome::Done(Ok(text)) = run_on(&handle, "echo again").await else {
            panic!("超时之后的命令仍应能在这条连接上执行");
        };
        assert_eq!(text, "echo again\n");
        assert_eq!(observed.connections.load(Ordering::SeqCst), 1);
    }

    /// 「命令还没发出」的失败分类：服务端拒绝开通道说明连接是好的（既不能据此
    /// 丢弃缓存连接，也不是连接失效）；传输层已断开才是连接失效。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unsent_failures_distinguish_refusal_from_dead_connection() {
        let observed = Arc::new(Observed::default());
        let addr = start_server(Arc::clone(&observed)).await;
        let handle = connect(addr).await;

        observed.refuse_on.store(1, Ordering::SeqCst);
        let ExecOutcome::Refused(err) = run_on(&handle, "echo hi").await else {
            panic!("开通道被拒绝时命令不应发出，且应归类为「服务端拒绝」");
        };
        assert!(
            !handle.is_closed(),
            "服务端拒绝开通道后连接本身仍然可用：{err}"
        );

        observed.refuse_on.store(0, Ordering::SeqCst);
        let _ = run_on(&handle, "bye").await;
        wait_until(|| handle.is_closed()).await;
        let ExecOutcome::NotSent { dead, .. } = run_on(&handle, "echo hi").await else {
            panic!("传输层已断，命令不应发出");
        };
        assert!(dead, "传输层已关闭应判定为连接失效");
    }

    // =========================================================================
    // 缓存 + exec：用真实回环连接驱动完整的取用 / 移出 / 重试 / 兜底逻辑
    // =========================================================================

    /// 测试用传输层：包一条到回环服务端的真实 russh 连接（执行走真实协议），
    /// 断开只记标记。
    struct FakeTransport {
        handle: Arc<russh::client::Handle<TestClient>>,
        conn_refs: AtomicUsize,
        disconnected: AtomicBool,
        /// 置位后表现为「半开」：连接看起来还在，开通道却等不到回复。
        force_open_dead: AtomicBool,
    }

    impl Transport for FakeTransport {
        fn is_closed(&self) -> bool {
            self.handle.is_closed()
        }

        fn conn_refs(&self) -> &AtomicUsize {
            &self.conn_refs
        }

        fn disconnect(&self) {
            self.disconnected.store(true, Ordering::SeqCst);
            let handle = Arc::clone(&self.handle);
            tokio::spawn(async move {
                let _ = handle
                    .disconnect(Disconnect::ByApplication, "bye", "en")
                    .await;
            });
        }

        fn exec<'a>(
            &'a self,
            command: &'a str,
            deadline: tokio::time::Instant,
            timeout: Duration,
        ) -> ExecFuture<'a> {
            if self.force_open_dead.load(Ordering::SeqCst) {
                return Box::pin(async {
                    ExecOutcome::NotSent {
                        dead: true,
                        err: AppError::Ssh("打开 channel 超时（测试模拟的半开连接）".into()),
                    }
                });
            }
            Box::pin(exec_on(&self.handle, command, deadline, timeout))
        }
    }

    /// 测试夹具：回环服务端 + 一个独立的缓存实例 + 计数。
    struct Harness {
        observed: Arc<Observed>,
        addr: SocketAddr,
        cache: Cache<FakeTransport>,
        /// 建连次数（客户端侧）。
        connects: Arc<AtomicUsize>,
        /// 建立过的全部传输层，按建立顺序（断言「是否已断开」用）。
        transports: Arc<StdMutex<Vec<Arc<FakeTransport>>>>,
        /// 置位后，之后新建的传输层都表现为「半开」。
        poison_new: AtomicBool,
        /// 建连闸门：设置后，新的建连停在「已开始、未建好」的状态，直到被放行
        /// （用来构造「建连进行到一半时发生了别的事」的时序）。
        gate: StdMutex<Option<Arc<tokio::sync::Notify>>>,
    }

    impl Harness {
        async fn new(keep_minutes: u32) -> Self {
            let observed = Arc::new(Observed::default());
            let addr = start_server(Arc::clone(&observed)).await;
            Self {
                observed,
                addr,
                cache: Cache::new(keep_minutes),
                connects: Arc::new(AtomicUsize::new(0)),
                transports: Arc::new(StdMutex::new(Vec::new())),
                poison_new: AtomicBool::new(false),
                gate: StdMutex::new(None),
            }
        }

        /// 让之后的建连停在半路；返回放行用的闸门。
        fn hold_connects(&self) -> Arc<tokio::sync::Notify> {
            let gate = Arc::new(tokio::sync::Notify::new());
            *self.gate.lock().unwrap() = Some(Arc::clone(&gate));
            gate
        }

        /// 恢复：之后的建连不再停顿。
        fn release_connects(&self) {
            *self.gate.lock().unwrap() = None;
        }

        /// `exec_cached` 用的建连闭包：到回环服务端建一条真实连接，并登记传输层。
        fn connector(
            &self,
        ) -> impl Fn(AuthMethod) -> BoxFuture<'static, AppResult<Arc<FakeTransport>>> + Send
        {
            let addr = self.addr;
            let connects = Arc::clone(&self.connects);
            let transports = Arc::clone(&self.transports);
            let poison_new = self.poison_new.load(Ordering::SeqCst);
            let gate = self.gate.lock().unwrap().clone();
            move |_auth| {
                let connects = Arc::clone(&connects);
                let transports = Arc::clone(&transports);
                let gate = gate.clone();
                Box::pin(async move {
                    connects.fetch_add(1, Ordering::SeqCst);
                    if let Some(gate) = gate {
                        gate.notified().await;
                    }
                    let handle = connect(addr).await;
                    let transport = Arc::new(FakeTransport {
                        handle: Arc::new(handle),
                        conn_refs: AtomicUsize::new(1),
                        disconnected: AtomicBool::new(false),
                        force_open_dead: AtomicBool::new(poison_new),
                    });
                    transports.lock().unwrap().push(Arc::clone(&transport));
                    Ok(transport)
                })
            }
        }

        /// 第 `i` 条建立的传输层。
        fn transport(&self, i: usize) -> Arc<FakeTransport> {
            self.transports.lock().unwrap()[i].clone()
        }

        /// 第 `i` 条建立的传输层是否已被要求断开。
        fn is_disconnected(&self, i: usize) -> bool {
            self.transports.lock().unwrap()[i]
                .disconnected
                .load(Ordering::SeqCst)
        }

        /// 在默认会话配置（凭据指纹 `cred_tag`）上执行一条命令。
        async fn run_as(
            &self,
            config: &Session,
            cred_tag: &str,
            command: &str,
        ) -> AppResult<String> {
            let tag = cred_tag.to_string();
            exec_cached(
                &self.cache,
                config,
                move || Ok((AuthMethod::password("pw".into()), tag.clone())),
                self.connector(),
                command,
                TIMEOUT,
            )
            .await
        }

        async fn run(&self, command: &str) -> AppResult<String> {
            self.run_as(&session("s1", "10.0.0.1", 22, "tom"), "tag", command)
                .await
        }
    }

    /// 连续两条命令只握手一次：第二条复用缓存里的连接。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exec_reuses_the_cached_connection() {
        let h = Harness::new(30).await;
        assert_eq!(h.run("echo hi").await.unwrap(), "echo hi\n");
        assert_eq!(h.run("echo again").await.unwrap(), "echo again\n");
        assert_eq!(h.connects.load(Ordering::SeqCst), 1, "两条命令只应建连一次");
        assert_eq!(h.observed.connections.load(Ordering::SeqCst), 1);
        assert_eq!(h.cache.len(), 1);
        assert!(!h.is_disconnected(0));
    }

    /// 「连接保持」为 0：每条命令用完即断，下次重新建连（即引入缓存之前的行为）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn keep_zero_reconnects_for_every_command() {
        let h = Harness::new(0).await;
        h.run("echo hi").await.unwrap();
        h.run("echo again").await.unwrap();
        assert_eq!(
            h.connects.load(Ordering::SeqCst),
            2,
            "连接保持为 0：每条命令都重新建连"
        );
        assert!(h.cache.is_empty(), "用完的连接不留在缓存里");
        wait_until(|| h.is_disconnected(0) && h.is_disconnected(1)).await;
    }

    /// 缓存连接「半开」：命令还没发出就失败 → 移出这条、换新连接重试一次。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dead_cached_connection_is_rebuilt_and_the_command_retried() {
        let h = Harness::new(30).await;
        h.run("echo hi").await.unwrap();
        h.transport(0).force_open_dead.store(true, Ordering::SeqCst);

        assert_eq!(h.run("echo again").await.unwrap(), "echo again\n");
        assert_eq!(h.connects.load(Ordering::SeqCst), 2, "换一条新连接重试");
        wait_until(|| h.is_disconnected(0)).await;
        assert_eq!(h.cache.len(), 1, "缓存里只留新的那条");
    }

    /// 只重建一次：重试之后仍在命令发出前失败，就如实回报错误——且失效的连接
    /// 要移出缓存，不能让之后的调用继续在它上面白等。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rebuilding_is_attempted_only_once() {
        let h = Harness::new(30).await;
        h.poison_new.store(true, Ordering::SeqCst);

        let err = h.run("echo hi").await.unwrap_err();
        assert!(err.to_string().contains("超时"), "{err}");
        assert_eq!(h.connects.load(Ordering::SeqCst), 2, "只重建一次");
        assert!(
            h.cache.is_empty(),
            "两次都在命令发出前失效的连接不得留在缓存里"
        );
        wait_until(|| h.is_disconnected(0) && h.is_disconnected(1)).await;
    }

    /// 命令已经发出后连接断了：只回报结果，**绝不重发**（非幂等命令被执行两次是
    /// 无法挽回的）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sent_command_is_never_resent_when_the_connection_drops() {
        let h = Harness::new(30).await;

        let started = Instant::now();
        let res = h.run("crash").await;
        assert!(res.is_ok(), "命令已发出，结果照常回报：{res:?}");
        assert!(started.elapsed() < TIMEOUT, "不应等到整体超时");
        assert_eq!(
            h.observed.crash_execs.load(Ordering::SeqCst),
            1,
            "命令只能被执行一次"
        );
        assert_eq!(
            h.connects.load(Ordering::SeqCst),
            1,
            "命令已发出，不得换连接重发"
        );

        // 服务端已经断开了这条连接：之后的调用换新连接照常执行。
        wait_until(|| h.transport(0).handle.is_closed()).await;
        assert_eq!(h.run("echo hi").await.unwrap(), "echo hi\n");
        assert_eq!(h.connects.load(Ordering::SeqCst), 2);
        assert_eq!(h.observed.crash_execs.load(Ordering::SeqCst), 1);
    }

    /// 服务端拒绝在缓存连接上再开通道（并发会话数达到上限）：改用一条一次性的
    /// 专用连接执行，用完即断；缓存连接保留。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_channel_falls_back_to_a_dedicated_connection() {
        let h = Harness::new(30).await;
        h.run("echo hi").await.unwrap();
        assert_eq!(h.connects.load(Ordering::SeqCst), 1);

        // 缓存的那条（第 1 条）连接拒绝再开通道。
        h.observed.refuse_on.store(1, Ordering::SeqCst);
        assert_eq!(
            h.run("echo via dedicated").await.unwrap(),
            "echo via dedicated\n"
        );
        assert_eq!(h.connects.load(Ordering::SeqCst), 2, "改用一条专用连接");
        assert_eq!(h.cache.len(), 1, "缓存连接保留");
        assert!(!h.is_disconnected(0));
        wait_until(|| h.is_disconnected(1)).await;

        // 拒绝解除后，继续复用缓存的那条。
        h.observed.refuse_on.store(0, Ordering::SeqCst);
        assert_eq!(h.run("echo hi").await.unwrap(), "echo hi\n");
        assert_eq!(h.connects.load(Ordering::SeqCst), 2);
    }

    /// 并发的首次调用只握手一次（建连串行化：MFA 只弹一次）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_first_calls_connect_once() {
        let h = Arc::new(Harness::new(30).await);

        let mut tasks = Vec::new();
        for _ in 0..4 {
            let h = Arc::clone(&h);
            tasks.push(tokio::spawn(async move { h.run("echo hi").await }));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap().unwrap(), "echo hi\n");
        }

        assert_eq!(
            h.connects.load(Ordering::SeqCst),
            1,
            "并发的首次调用只应建连一次"
        );
        assert_eq!(h.observed.connections.load(Ordering::SeqCst), 1);
    }

    /// 多机热切换：移出授权集合的机器连接断开，仍在集合里的继续复用。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn retain_only_drops_removed_machines() {
        let h = Harness::new(30).await;
        let s1 = session("s1", "10.0.0.1", 22, "tom");
        let s2 = session("s2", "10.0.0.1", 22, "tom");
        h.run_as(&s1, "tag", "echo hi").await.unwrap();
        h.run_as(&s2, "tag", "echo hi").await.unwrap();
        assert_eq!(h.cache.len(), 2);

        h.cache.retain_only(std::slice::from_ref(&s1.id));
        assert_eq!(h.cache.len(), 1);
        wait_until(|| h.is_disconnected(1)).await;
        assert!(!h.is_disconnected(0), "仍在授权集合里的机器不断开");

        h.run_as(&s1, "tag", "echo again").await.unwrap();
        assert_eq!(
            h.connects.load(Ordering::SeqCst),
            2,
            "仍在集合里的机器继续复用"
        );
    }

    /// 移出缓存不掐断在途调用：连接要等最后一个使用方离开才断开。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn draining_does_not_cut_off_an_in_flight_call() {
        let h = Harness::new(30).await;
        h.run("echo hi").await.unwrap();

        // 一个在途调用占住这条连接（取到的就是缓存的那条，没有新建）。
        let config = session("s1", "10.0.0.1", 22, "tom");
        let usage = h
            .cache
            .acquire(
                &config,
                Owner::Exec,
                Some("tag"),
                || Ok((AuthMethod::password("pw".into()), "tag".into())),
                h.connector(),
            )
            .await
            .unwrap();
        assert_eq!(h.connects.load(Ordering::SeqCst), 1);

        h.cache.drain();
        assert!(h.cache.is_empty());
        assert!(!h.is_disconnected(0), "仍有在途调用，不得断开");

        // 在途调用在（已移出缓存的）连接上照常执行完。
        let outcome = usage
            .entry
            .transport
            .exec("echo in flight", deadline_after(TIMEOUT), TIMEOUT)
            .await;
        let ExecOutcome::Done(Ok(text)) = outcome else {
            panic!("在途调用应能执行完：{outcome:?}");
        };
        assert_eq!(text, "echo in flight\n");
        assert!(!h.is_disconnected(0), "在途调用还没结束，不得断开");

        drop(usage);
        wait_until(|| h.is_disconnected(0)).await;
    }

    /// 改了密码（凭据指纹变了）或地址（配置 id 不变）：缓存里的连接不再对应，
    /// 断开旧的、按新的重建。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changed_credentials_or_address_rebuild_the_connection() {
        let h = Harness::new(30).await;
        let config = session("s1", "10.0.0.1", 22, "tom");

        h.run_as(&config, "tag-a", "echo hi").await.unwrap();
        h.run_as(&config, "tag-b", "echo hi").await.unwrap();
        assert_eq!(h.connects.load(Ordering::SeqCst), 2, "凭据变了应重建");
        wait_until(|| h.is_disconnected(0)).await;
        assert_eq!(h.cache.len(), 1, "旧连接不留在缓存里");

        let moved = session("s1", "10.0.0.2", 22, "tom");
        h.run_as(&moved, "tag-b", "echo hi").await.unwrap();
        assert_eq!(h.connects.load(Ordering::SeqCst), 3, "地址变了应重建");
        wait_until(|| h.is_disconnected(1)).await;
        assert_eq!(h.cache.len(), 1);
    }

    /// 空闲回收只动指定归属的连接；堡垒机基础连接由堡垒机模块按自己的规则释放。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_release_only_touches_the_given_owner() {
        let h = Harness::new(30).await;
        let exec_config = session("s1", "10.0.0.1", 22, "tom");
        h.run_as(&exec_config, "tag", "echo hi").await.unwrap();

        let bastion_config = session("bastion", "10.0.0.9", 22, "ops");
        let base = h
            .cache
            .acquire(
                &bastion_config,
                Owner::Bastion,
                None,
                || Ok((AuthMethod::password("pw".into()), "tag".into())),
                h.connector(),
            )
            .await
            .unwrap();
        drop(base);
        assert_eq!(h.cache.len(), 2);

        h.cache.release_idle(Duration::ZERO, Owner::Exec);
        assert_eq!(h.cache.len(), 1);
        wait_until(|| h.is_disconnected(0)).await;
        assert!(
            !h.is_disconnected(1),
            "堡垒机基础连接不受 exec 空闲回收影响"
        );

        h.cache.release(&bastion_config.id);
        assert!(h.cache.is_empty());
        wait_until(|| h.is_disconnected(1)).await;
    }

    /// 正在执行命令的连接不按空闲回收——即使「连接保持」比命令耗时还短。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_release_skips_connections_in_use() {
        let h = Harness::new(30).await;
        h.run("echo hi").await.unwrap();

        // 一个在途命令占住缓存里的连接。
        let config = session("s1", "10.0.0.1", 22, "tom");
        let usage = h
            .cache
            .acquire(
                &config,
                Owner::Exec,
                Some("tag"),
                || Ok((AuthMethod::password("pw".into()), "tag".into())),
                h.connector(),
            )
            .await
            .unwrap();
        h.cache.release_idle(Duration::ZERO, Owner::Exec);
        assert_eq!(h.cache.len(), 1, "有在途命令的连接不算空闲");
        assert!(!h.is_disconnected(0));

        // 命令结束后才算空闲。
        drop(usage);
        h.cache.release_idle(Duration::ZERO, Owner::Exec);
        assert!(h.cache.is_empty());
        wait_until(|| h.is_disconnected(0)).await;
    }

    /// 建连进行到一半时服务被停止：建好的连接只服务当前这次调用、用完即断，不进
    /// 缓存——否则服务停止后会残留一条没人回收的已认证连接。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connection_built_while_the_cache_is_drained_is_not_cached() {
        let h = Arc::new(Harness::new(30).await);
        let gate = h.hold_connects();

        let task = tokio::spawn({
            let h = Arc::clone(&h);
            async move { h.run("echo hi").await }
        });
        // 等这次调用走进建连……
        wait_until(|| h.connects.load(Ordering::SeqCst) == 1).await;
        // ……此时缓存被整体清理（服务停止）。
        h.cache.drain();
        gate.notify_one();

        assert_eq!(task.await.unwrap().unwrap(), "echo hi\n");
        assert!(h.cache.is_empty(), "清理之后才建好的连接不得进入缓存");
        wait_until(|| h.is_disconnected(0)).await;

        // 之后的调用照常建连并缓存。
        h.release_connects();
        h.run("echo again").await.unwrap();
        assert_eq!(h.cache.len(), 1);
    }

    /// 机器在建连进行到一半时被移出授权集合：建好的连接只服务当前这次调用，不进
    /// 缓存；仍在集合里的机器不受影响。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_machine_removed_while_connecting_is_not_cached() {
        let h = Arc::new(Harness::new(30).await);
        let s1 = session("s1", "10.0.0.1", 22, "tom");
        let s2 = session("s2", "10.0.0.1", 22, "tom");
        h.run_as(&s1, "tag", "echo hi").await.unwrap();
        assert_eq!(h.cache.len(), 1);

        let gate = h.hold_connects();
        let task = tokio::spawn({
            let h = Arc::clone(&h);
            let s2 = s2.clone();
            async move { h.run_as(&s2, "tag", "echo on s2").await }
        });
        wait_until(|| h.connects.load(Ordering::SeqCst) == 2).await;
        // ……此时 s2 被移出授权集合。
        h.cache.retain_only(std::slice::from_ref(&s1.id));
        gate.notify_one();

        assert_eq!(task.await.unwrap().unwrap(), "echo on s2\n");
        assert_eq!(h.cache.len(), 1, "被移出的机器的连接不得进入缓存");
        wait_until(|| h.is_disconnected(1)).await;
        assert!(!h.is_disconnected(0), "仍在集合里的机器不受影响");
    }
}
