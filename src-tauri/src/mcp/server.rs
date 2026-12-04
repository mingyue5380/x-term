//! MCP 服务端：基于 axum 0.7 的 HTTP + SSE 传输。
//!
//! 协议子集（JSON-RPC 2.0 over HTTP+SSE）：
//! - `GET /sse`：建立 SSE 长连接。服务端先发
//!   `event: endpoint\ndata: /messages?sessionId=<id>`，随后保持连接并把后续 POST
//!   的 JSON-RPC 响应通过该 SSE 流推送回客户端。
//! - `POST /messages?sessionId=<id>`：接收 JSON-RPC 请求（`initialize` /
//!   `tools/list` / `tools/call`，以及本地技能的 `resources/*` / `prompts/*`），
//!   解析后异步执行，结果通过对应 sessionId 的 SSE
//!   连接推送。POST 本身返回 HTTP 202（无 body）。
//!
//! # 安全
//! - Bearer token 校验（`Authorization: Bearer <token>` 或 `?token=<token>`）。
//! - 默认仅绑定 `127.0.0.1`；监听地址可由用户配置为 0.0.0.0 / 局域网 IP，
//!   暴露风险由用户自行承担。
//! - exec_* 工具调用必须经人工确认（见 [`crate::mcp::approval`]）。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Router,
};
use futures::stream;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::AppHandle;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinHandle;

use crate::error::{AppError, AppResult};
use crate::mcp::approval::{ApprovalRequest, McpKind, SharedApprovalRegistry};
use crate::mcp::bastion;
use crate::mcp::conn;
use crate::mcp::exec;
use crate::mcp::skills;
use crate::mcp::tools;
use crate::state::AppState;

/// MCP 协议版本（与 Claude Desktop 等客户端协商用）。
const PROTOCOL_VERSION: &str = "2024-11-05";

/// 资源上限（防御持 token 的恶意/故障客户端打爆本机资源）：
/// - 并发工具调用数上限（每个调用最长可阻塞 5 分钟等人工确认 + 30s 执行）；
/// - SSE 长连接数上限（每个连接占一个后台任务 + 一个 channel 缓冲）；
/// - 每个 SSE 连接的待推送响应队列长度（客户端不读时限制内存堆积）。
const MAX_CONCURRENT_CALLS: usize = 16;
const MAX_SSE_CLIENTS: usize = 32;
const SSE_CHANNEL_CAPACITY: usize = 256;
/// 向 SSE channel 推送响应的最长等待时间。
///
/// channel 有界，客户端停止读取但 TCP 未断时发送端会永久阻塞；而发送方持有
/// `call_slots` 并发许可——许可被无限期占住会让整个服务永久"繁忙"。超时即
/// 丢弃响应（客户端已不读，重发无意义）并释放许可。
const SSE_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Streamable HTTP 会话的空闲保留时长。
///
/// 会话表只用于诊断日志和「请求来自哪个客户端」的标注，过期只影响标注（未知
/// 会话本来就宽松放行），所以给得比较长：客户端可能闲置几小时才调一次工具。
const STREAMABLE_SESSION_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// Streamable HTTP 会话表上限：超过后淘汰最久未活动的会话。
const STREAMABLE_SESSION_MAX: usize = 4096;

// ===========================================================================
// 全局服务端句柄（按 kind 管理：SSH MCP / DB MCP 各一个实例）
// ===========================================================================

/// 服务端运行状态（供命令查询/前端展示）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStatus {
    pub running: bool,
    pub host: String,
    pub port: u16,
    /// 完整 SSE 入口 URL（如 `http://127.0.0.1:8765/sse`）。
    pub endpoint: String,
}

/// 全局运行中服务端的句柄（JoinHandle + shutdown 信号 + 状态）。
struct ServerHandle {
    join: JoinHandle<()>,
    /// abort 兜底（与 join 解耦：join 被 timeout 消费后仍可 abort）。
    abort: tokio::task::AbortHandle,
    shutdown_tx: tokio::sync::oneshot::Sender<()>,
    /// 通知所有 SSE 长连接结束（停止服务时先断开，避免 graceful shutdown 被
    /// 常驻 SSE 连接阻塞、端口无法释放）。
    sse_shutdown: Arc<tokio::sync::Notify>,
    status: McpServerStatus,
    /// 路由共享状态（`mcp_rebind` 热切换绑定资源时直接改这里的字段）。
    shared: Arc<SharedState>,
}

/// 两个 kind 各自最多一个运行实例：Ssh / Db。
static SERVERS: Lazy<Mutex<HashMap<McpKind, ServerHandle>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// 运行时运行模式（per-kind，"manual"/"whitelist"/"auto"/"full"）。`mcp_save_config`
/// 更新此值，改后立即生效无需重启。
static RUN_MODES: Lazy<Mutex<HashMap<McpKind, String>>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// 设置指定 kind 的运行模式（由 commands::mcp 的启动/保存配置调用）。
pub fn set_run_mode(kind: McpKind, mode: &str) {
    let m = match mode {
        "whitelist" | "auto" | "full" => mode.to_string(),
        _ => "manual".to_string(),
    };
    RUN_MODES.lock().insert(kind, m);
}

/// 查询指定 kind 的运行模式。还没写入过（服务未启动、也没保存过配置）时回退
/// `"manual"`——这是运行时映射的兜底，不是配置默认值（后者见
/// `commands::mcp` 的 `default_run_mode`，启动 / 保存配置时会写入这里）。
pub fn run_mode_of(kind: McpKind) -> String {
    RUN_MODES
        .lock()
        .get(&kind)
        .cloned()
        .unwrap_or_else(|| "manual".into())
}

/// 运行模式的中文标签（执行日志头部用）。
fn run_mode_label(mode: &str) -> &'static str {
    match mode {
        "whitelist" => "白名单运行",
        "auto" => "自动运行",
        "full" => "完全访问",
        _ => "手动运行",
    }
}

/// `multi` 资源模式的名称：SSH 叫多机、DB 叫多会话（报错与日志文案用）。
pub(crate) fn multi_mode_label(kind: McpKind) -> &'static str {
    match kind {
        McpKind::Db => "多会话",
        _ => "多机",
    }
}

/// `multi` 模式下「勾选对象」的叫法：SSH 是机器、DB 是数据库连接（报错与日志
/// 文案用）。
pub(crate) fn multi_target_noun(kind: McpKind) -> &'static str {
    match kind {
        McpKind::Db => "数据库连接",
        _ => "机器",
    }
}

/// 查询指定 kind 的服务端状态（未启动时返回 running=false）。
pub fn mcp_server_status(kind: McpKind) -> McpServerStatus {
    let guard = SERVERS.lock();
    match guard.get(&kind) {
        Some(h) => h.status.clone(),
        None => McpServerStatus {
            running: false,
            host: String::new(),
            port: 0,
            endpoint: String::new(),
        },
    }
}

/// 查询 SSH MCP 是否正以堡垒机模式运行。
///
/// 供 `bastion::stop_all` 区分「正常停止」与「停止后立即重启」的竞态：
/// - 未运行（正常停止）：回收全部堡垒机会话；
/// - 以堡垒机模式重新运行：跳过回收（旧会话仍可用，且新实例会重启空闲
///   回收任务兜底），避免误杀重启间隙建立的会话；
/// - 以其它模式重新运行：回收（堡垒机使用已结束，不再有回收任务清理）。
pub(crate) fn ssh_bastion_mode_running() -> bool {
    let guard = SERVERS.lock();
    match guard.get(&crate::mcp::approval::McpKind::Ssh) {
        Some(h) => h.shared.resource_mode == "bastion",
        None => false,
    }
}

/// 资源模式按 kind 规范化（启动时固化，纯函数便于单测）。
///
/// - `client`：三个 kind 通用；
/// - `multi`（多机 / 多会话）：仅 SSH（多机）与 DB（多会话）；
/// - `bastion`：仅 SSH；
/// - kind 不支持的模式回退 `bound` 并告警，其余未知值一律按 `bound`。
fn resolve_resource_mode(kind: McpKind, mode: &str) -> &'static str {
    match mode {
        "client" => "client",
        "multi" if matches!(kind, McpKind::Ssh | McpKind::Db) => "multi",
        "bastion" if kind == McpKind::Ssh => "bastion",
        "multi" | "bastion" => {
            log::warn!(
                "[mcp] {} 不支持{}模式，已回退为单资源绑定",
                kind.label(),
                if mode == "multi" {
                    "多机 / 多会话"
                } else {
                    "堡垒机"
                }
            );
            "bound"
        }
        _ => "bound",
    }
}

/// 启动 MCP 服务端。
///
/// 绑定 `host:port`，用 `token` 做 Bearer 校验。成功后后台 spawn 一个 axum 任务运行，
/// 句柄存入全局 [`SERVERS`]。host 允许任意监听地址（0.0.0.0 / 局域网 IP 亦可，
/// 暴露风险由用户自行承担）。
///
/// `bound_resource_id` 是该 MCP 绑定的资源 id（SSH 会话 id 或 DB profile id，或
/// bound_source=terminal 时的终端实例 id），执行工具时按此 id 解析目标；
/// `resource_mode == "client"`（客户端直连）时传 `None`，目标与凭据由调用方在
/// 工具参数中传入。若该 kind 已有实例运行则返回错误。
///
/// `bound_resource_ids` 是多机 / 多会话模式（`resource_mode == "multi"`，SSH 为
/// 会话 id 集合、DB 为 profile id 集合）绑定的资源 id 集合；其它模式传空 Vec。
///
/// `conn_keep_minutes` 是「连接保持」时长（分钟，仅 SSH kind 使用）：会话配置 /
/// 多机模式的 exec 连接缓存、堡垒机模式的基础连接空闲多久后断开，0 = 不保持。
///
/// `bastion` 是堡垒机模式的运行参数（登录后命令 / 会话空闲回收），其它模式忽略。
#[allow(clippy::too_many_arguments)]
pub async fn start_mcp_server(
    kind: McpKind,
    app: AppHandle,
    state: AppState,
    host: String,
    port: u16,
    token: String,
    bound_resource_id: Option<String>,
    bound_resource_ids: Vec<String>,
    read_only_resource_ids: Vec<String>,
    bound_source: String,
    bound_database: Option<String>,
    resource_mode: String,
    run_mode: String,
    enable_log: bool,
    conn_keep_minutes: u32,
    bastion: bastion::BastionOptions,
) -> AppResult<()> {
    {
        let guard = SERVERS.lock();
        if guard.contains_key(&kind) {
            return Err(AppError::InvalidInput(format!(
                "{} 已在运行，请先停止",
                kind.label()
            )));
        }
    }

    // 启动时设置运行模式。
    set_run_mode(kind, &run_mode);

    // 资源模式规范化：见 [`resolve_resource_mode`]。
    let resource_mode = resolve_resource_mode(kind, &resource_mode).to_string();
    let bound_resource_id = bound_resource_id.unwrap_or_default();
    // 多机 / 多会话模式：空集合视为配置错误（启动前应已校验，双保险）。
    if resource_mode == "multi" && bound_resource_ids.is_empty() {
        return Err(AppError::Config(format!(
            "{} 未勾选任何{}：请先在 MCP 页面勾选至少一个",
            kind.label(),
            multi_target_noun(kind)
        )));
    }
    // 单连接只读集合（仅 DB + multi 有效，限定为已勾选集合的子集）。
    let read_only_set: HashSet<String> = if kind == McpKind::Db && resource_mode == "multi" {
        read_only_resource_ids
            .into_iter()
            .filter(|id| bound_resource_ids.contains(id))
            .collect()
    } else {
        HashSet::new()
    };
    // 绑定来源规范化：仅 "terminal" 视为终端标签页绑定，其余一律按 "config"。
    // （commands 层已校验合法性，这里双保险。）
    let bound_source = if bound_source == "terminal" {
        "terminal"
    } else {
        "config"
    };

    // 绑定监听端口：填什么就 bind 什么（IP / 主机名均可，由系统解析；
    // 地址不存在、不可用或端口被占用时启动失败并返回错误）。
    let listener = TcpListener::bind((host.as_str(), port)).await.map_err(|e| {
        AppError::Io(std::io::Error::new(
            e.kind(),
            format!(
                "绑定 {}:{} 失败（地址不存在/不可用或端口被占用）: {}",
                host, port, e
            ),
        ))
    })?;
    let bound_addr = listener.local_addr().map_err(|e| {
        AppError::Io(std::io::Error::new(
            e.kind(),
            format!("获取本地地址失败: {}", e),
        ))
    })?;
    let bound_port = bound_addr.port();

    // 创建执行日志文件（若开启）。
    let log_path: Option<PathBuf> = if enable_log {
        let log_dir = state.data_dir.join("mcp-logs");
        let _ = std::fs::create_dir_all(&log_dir);
        let ts = chrono::Local::now().format("%Y%m%d_%H%M%S");
        let kind_str = match kind {
            McpKind::Ssh => "ssh",
            McpKind::Db => "db",
            McpKind::File => "file",
        };
        let path = log_dir.join(format!("mcp-{}-{}.log", kind_str, ts));
        let bound_desc = if resource_mode == "client" {
            "(客户端直连，未绑定)".to_string()
        } else if resource_mode == "multi" {
            // 启动时快照授权目标清单（热切换的变更由逐条执行日志体现）。
            match kind {
                McpKind::Db => exec::multi_databases(&state, &bound_resource_ids)
                    .map(|ds| {
                        format!(
                            "(多会话 {} 个) {}",
                            ds.len(),
                            ds.iter()
                                .map(|d| {
                                    if read_only_set.contains(&d.id) {
                                        format!("{}[只读]", d.display_name)
                                    } else {
                                        d.display_name.clone()
                                    }
                                })
                                .collect::<Vec<_>>()
                                .join("、")
                        )
                    })
                    .unwrap_or_else(|e| format!("(多会话) 连接清单解析失败: {}", e)),
                _ => exec::multi_machines(&state, &bound_resource_ids)
                    .map(|ms| {
                        format!(
                            "(多机 {} 台) {}",
                            ms.len(),
                            ms.iter()
                                .map(|m| m.display_name.as_str())
                                .collect::<Vec<_>>()
                                .join("、")
                        )
                    })
                    .unwrap_or_else(|e| format!("(多机) 机器清单解析失败: {}", e)),
            }
        } else if resource_mode == "bastion" {
            format!(
                "(堡垒机) {}",
                exec::session_name_by_id(&state, &bound_resource_id)
            )
        } else if bound_source == "terminal" {
            format!("(终端标签页) {}", bound_resource_id)
        } else {
            bound_resource_id.clone()
        };
        let header = format!(
            "=== X-Term {} 执行日志 ===\n启动时间: {}\n监听: {}:{}\n资源模式: {}\n绑定资源: {}\n绑定数据库: {}\n运行模式: {}\n---\n",
            kind.label(),
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            host,
            port,
            resource_mode,
            bound_desc,
            bound_database.as_deref().unwrap_or("(默认)"),
            run_mode_label(&run_mode),
        );
        let _ = std::fs::write(&path, header);
        log::info!("[mcp] {} 日志文件: {}", kind.label(), path.display());
        Some(path)
    } else {
        None
    };

    // 共享给所有路由：app 句柄、AppState 克隆、kind、token、绑定资源 id、SSE 客户端表。
    let sse_shutdown: Arc<tokio::sync::Notify> = Arc::new(tokio::sync::Notify::new());
    let shared = Arc::new(SharedState {
        app: app.clone(),
        state: state.clone(),
        kind,
        resource_mode: resource_mode.to_string(),
        bound_source: Mutex::new(bound_source.to_string()),
        bound_resource_id: Mutex::new(bound_resource_id),
        bound_resource_ids: Mutex::new(bound_resource_ids),
        read_only_resource_ids: Mutex::new(read_only_set),
        bound_database,
        token: Mutex::new(token),
        clients: Arc::new(Mutex::new(HashMap::new())),
        client_names: Arc::new(Mutex::new(HashMap::new())),
        streamable_sessions: Arc::new(Mutex::new(HashMap::new())),
        sse_shutdown: sse_shutdown.clone(),
        call_slots: Arc::new(Semaphore::new(MAX_CONCURRENT_CALLS)),
        sse_slots: Arc::new(Semaphore::new(MAX_SSE_CLIENTS)),
        log_path,
    });

    // CORS：允许所有来源/方法/头（MCP 客户端需要）。
    let cors = tower_http::cors::CorsLayer::very_permissive();

    let app_router = Router::new()
        .route("/mcp", post(mcp_handler).delete(mcp_delete_handler))
        .route("/sse", get(sse_handler))
        .route("/messages", post(messages_handler))
        .layer(cors)
        .with_state(shared.clone());

    // shutdown 信号。
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let serve = axum::serve(listener, app_router).with_graceful_shutdown(async move {
        let _ = shutdown_rx.await;
    });

    let status = McpServerStatus {
        running: true,
        host: host.clone(),
        port: bound_port,
        endpoint: format!("http://{}:{}/mcp", host, bound_port),
    };
    log::info!("[mcp] {} 已启动: {}", kind.label(), status.endpoint);

    // 并发启动竞态防护：注册前在锁内再检查一次。两个并发 start（如不同端口）
    // 可能都通过函数开头的 contains 检查；这里若发现已有实例，drop serve 关闭
    // 已绑定的 listener 后报错，避免产生无法停止的孤儿服务。
    {
        let mut guard = SERVERS.lock();
        if guard.contains_key(&kind) {
            drop(serve);
            log::warn!("[mcp] {} 已在运行（并发启动），已释放本次绑定", kind.label());
            return Err(AppError::InvalidInput(format!(
                "{} 已在运行，请先停止",
                kind.label()
            )));
        }
        let join = tokio::spawn(async move {
            if let Err(e) = serve.await {
                log::error!("[mcp] {} axum 服务退出出错: {}", kind.label(), e);
            }
        });
        let abort = join.abort_handle();
        guard.insert(
            kind,
            ServerHandle {
                join,
                abort,
                shutdown_tx,
                sse_shutdown,
                status,
                shared,
            },
        );
    }

    // SSH kind：回收任务与「连接保持」时长对各模式通用——会话配置 / 多机模式的
    // exec 连接缓存、堡垒机模式的会话与基础连接，都由它按空闲回收（在
    // stop_mcp_server 的同步段里停止）。
    if kind == McpKind::Ssh {
        conn::set_keep_minutes(conn_keep_minutes);
        bastion::start_reaper();
    }
    // 堡垒机模式：注入运行参数。
    if resource_mode == "bastion" {
        let login_cmd = bastion.post_login_command.trim().to_string();
        let keep = conn::keep_minutes();
        let session_idle = bastion.session_idle_minutes;
        bastion::configure(bastion);
        log::info!(
            "[mcp] SSH MCP 堡垒机模式：登录后命令「{}」｜连接保持 {}｜会话空闲回收 {}",
            if login_cmd.is_empty() {
                "（未配置）"
            } else {
                &login_cmd
            },
            if keep == 0 {
                "不保持（用完即断）".to_string()
            } else {
                format!("{} 分钟", keep)
            },
            if session_idle == 0 {
                "已关闭".to_string()
            } else {
                format!("{} 分钟", session_idle)
            }
        );
    }

    Ok(())
}

/// 停止指定 kind 的 MCP 服务端。
///
/// 先通知所有 SSE 长连接结束（否则 graceful shutdown 会被常驻连接无限阻塞、
/// 端口无法释放），再发 shutdown 信号；若 3 秒内任务未退出则 abort 兜底。
pub fn stop_mcp_server(kind: McpKind) -> AppResult<()> {
    let handle = {
        let mut guard = SERVERS.lock();
        guard.remove(&kind)
    };
    match handle {
        Some(h) => {
            // 1. 主动结束所有 SSE 长连接（它们不结束，axum graceful shutdown
            //    会一直等待，端口永远释放不了）。
            h.sse_shutdown.notify_waiters();
            // 2. 发送 graceful shutdown 信号，让 axum 优雅退出。
            let _ = h.shutdown_tx.send(());
            // 3. SSH kind：在**同步段**里先收掉「服务停止就该结束」的两样——已认证
            //    连接缓存（在途调用结束后才真正断开）与回收任务。之后的异步清理
            //    不能再碰它们：「停止后立即重启」时它可能晚于新实例启动，误伤新
            //    实例刚建立的连接与回收任务。
            // 4. 堡垒机模式：断开全部堡垒机会话（与 5 的兜底任务一样，本函数是
            //    同步的，须经 async_runtime spawn）。
            if kind == McpKind::Ssh {
                conn::drain();
                bastion::stop_reaper();
                tauri::async_runtime::spawn(async move {
                    bastion::stop_all().await;
                });
            }
            // 5. 兜底任务：3 秒后仍未退出则 abort（abort 与 join 解耦，join 被
            //    timeout 消费后仍可 abort）。
            let join = h.join;
            let abort = h.abort;
            // 注意：本函数是同步的（经同步 Tauri 命令在主线程调用，无 tokio 运行时
            // 上下文），不能直接用 tokio::spawn（会 panic 导致整个程序崩溃）。
            // tauri::async_runtime::spawn 内部会先 enter 运行时，任意线程均可安全调用。
            tauri::async_runtime::spawn(async move {
                match tokio::time::timeout(std::time::Duration::from_secs(3), join).await {
                    Ok(_) => {}
                    Err(_) => {
                        abort.abort();
                        log::warn!("[mcp] 服务停止超时（3s），已强制 abort");
                    }
                }
            });
            log::info!("[mcp] {} 已停止", kind.label());
            Ok(())
        }
        None => Err(AppError::InvalidInput(format!("{} 未运行", kind.label()))),
    }
}

/// 运行中热切换绑定的资源（会话配置 / 终端标签页），立即生效无需重启。
///
/// 由 `commands::mcp::mcp_rebind` 调用：`bound_source` 已规范化（"config"|"terminal"），
/// `resource_id` 已做存在性校验。服务未运行时返回错误（此时只需保存配置，
/// 启动时自然生效）。
pub fn rebind_mcp(kind: McpKind, bound_source: &str, resource_id: &str) -> AppResult<()> {
    let guard = SERVERS.lock();
    match guard.get(&kind) {
        Some(h) => {
            let previous = h.shared.bound_resource_id.lock().clone();
            *h.shared.bound_source.lock() = bound_source.to_string();
            *h.shared.bound_resource_id.lock() = resource_id.to_string();
            // 换绑后旧资源已不在授权范围内：它的缓存连接立即移出（会话配置 /
            // 堡垒机模式；在途调用结束后才真正断开，不掐断正在执行的命令）。
            if previous != resource_id {
                conn::release(&previous);
            }
            log::info!(
                "[mcp] {} 热切换绑定：来源 {}, 资源 {}",
                kind.label(),
                bound_source,
                resource_id
            );
            Ok(())
        }
        None => Err(AppError::InvalidInput(format!(
            "{} 未运行，无需热切换（配置已保存，启动时生效）",
            kind.label()
        ))),
    }
}

/// 运行中更换 token，立即生效无需重启。
///
/// 由 `commands::mcp::mcp_generate_token`（重新生成）与 `rotate_running_tokens`
/// （`mcp.json` 被备份导入 / 配置同步整体替换）调用。此后旧 token 立即失效：
/// 每个请求（`/mcp`、`/messages`、`GET /sse`）都重新校验；已建立的 SSE 长连接
/// 一并断开，持旧 token 的客户端重连也过不了校验。
///
/// 历史缺陷（2026-11-26 审查 P1）：此前新 token 只写进配置文件，运行中的服务
/// 仍用启动时捕获的那份——token 泄露后点「重新生成」，旧 token 到重启前都有效。
///
/// 返回服务是否在运行且 token 确实变了（未运行时只需保存配置，启动时自然生效；
/// 值没变则不动，免得白白踢掉在线的 SSE 连接）。
pub fn rotate_token(kind: McpKind, token: &str) -> bool {
    let guard = SERVERS.lock();
    let Some(h) = guard.get(&kind) else {
        return false;
    };
    let mut current = h.shared.token.lock();
    if *current == token {
        return false;
    }
    *current = token.to_string();
    drop(current);
    // 断开存量 SSE 长连接：它们是凭旧 token 建立的。
    h.sse_shutdown.notify_waiters();
    log::info!("[mcp] {} 已更换 token，存量 SSE 连接已断开", kind.label());
    true
}

/// 运行中热切换多机 / 多会话模式的授权目标集合，立即生效无需重启。
///
/// 由 `commands::mcp::mcp_rebind_multi` 调用（ids 已做存在性校验）：SSH 传会话
/// id 集合，DB 传 profile id 集合。热切换后 tools/list 会按新集合生成 target
/// 枚举；已建立的客户端会话可能缓存旧 schema，其旧 target 会执行失败并收到
/// 可用目标清单，模型可自行纠正。服务未运行或非 multi 模式时返回错误。
pub fn rebind_mcp_multi(
    kind: McpKind,
    resource_ids: &[String],
    read_only_ids: &[String],
) -> AppResult<()> {
    let guard = SERVERS.lock();
    match guard.get(&kind) {
        Some(h) => {
            if h.shared.resource_mode != "multi" {
                return Err(AppError::InvalidInput(format!(
                    "{} 当前不在{}模式运行（切换模式需重启服务）",
                    kind.label(),
                    multi_mode_label(kind)
                )));
            }
            *h.shared.bound_resource_ids.lock() = resource_ids.to_vec();
            let ro_set: HashSet<String> = if kind == McpKind::Db {
                read_only_ids
                    .iter()
                    .filter(|id| resource_ids.contains(id))
                    .cloned()
                    .collect()
            } else {
                HashSet::new()
            };
            let ro_count = ro_set.len();
            *h.shared.read_only_resource_ids.lock() = ro_set;
            // 移出授权集合的机器：缓存连接立即移出（在途调用结束后才真正断开，
            // 不掐断正在执行的命令）。**仅 SSH**：连接缓存按会话配置 id 归属
            // SSH MCP，DB 的 profile id 与之无关——拿 DB 的 id 集合去 retain 会把
            // 正在运行的 SSH MCP 的缓存连接全部误清。
            if kind == McpKind::Ssh {
                conn::retain_only(resource_ids);
            }
            log::info!(
                "[mcp] {} {}模式热切换：{} 个{}{}",
                kind.label(),
                multi_mode_label(kind),
                resource_ids.len(),
                multi_target_noun(kind),
                if kind == McpKind::Db && ro_count > 0 {
                    format!("（其中只读 {} 个）", ro_count)
                } else {
                    String::new()
                }
            );
            Ok(())
        }
        None => Err(AppError::InvalidInput(format!(
            "{} 未运行，无需热切换（配置已保存，启动时生效）",
            kind.label()
        ))),
    }
}

// ===========================================================================
// 共享状态
// ===========================================================================

/// 每个 SSE 连持有一个发送端：用于把 JSON-RPC 响应推回该连接。
///
/// 有界 channel（容量 [`SSE_CHANNEL_CAPACITY`]）：客户端不读时发送端
/// `send().await` 阻塞而不是无限堆积内存。
type SseSender = mpsc::Sender<String>;

/// 路由共享状态。
struct SharedState {
    app: AppHandle,
    state: AppState,
    /// 该实例是 SSH MCP 还是 DB MCP（决定对外暴露哪个工具）。
    kind: McpKind,
    /// 资源模式："bound"（绑定本地资源）| "client"（客户端直连，目标/凭据来自参数）
    /// | "multi"（多机 / 多会话：SSH 绑定一组会话、DB 勾选一组连接，由外部 AI 按
    /// target 参数自选目标）。决定工具定义、目标解析与确认请求的脱敏行为。
    resource_mode: String,
    /// 绑定来源："config"（绑定会话配置，执行时新建短连接，默认）|
    /// "terminal"（绑定已打开的终端标签页，命令写入该终端 PTY 执行，支持
    /// A→B→C 跳板嵌套场景）。仅 SSH kind + bound 模式有效。
    /// 用 Mutex 包裹支持运行中热切换（`mcp_rebind`）。
    bound_source: Mutex<String>,
    /// 绑定的资源 id：SSH 会话 id / DB profile id（bound_source=config）或
    /// 终端实例 id（bound_source=terminal）。工具执行时按此 id 解析目标，
    /// 外部客户端无需传连接名。client 模式下为空串。
    bound_resource_id: Mutex<String>,
    /// multi 模式绑定的授权目标 id 集合（SSH 会话 id / DB profile id；其它模式
    /// 为空）。用 Mutex 包裹支持运行中热切换（`mcp_rebind_multi`）；执行时按
    /// target 展示名在其中路由。
    bound_resource_ids: Mutex<Vec<String>>,
    /// DB + multi 模式下标记为「只读」的 profile id 集合（支持 `mcp_rebind_multi`
    /// 热切换）：只放行只读 SQL 与 `export_sql`，写语句与 `source_sql` 硬拦截。
    read_only_resource_ids: Mutex<HashSet<String>>,
    /// 绑定的具体数据库名（仅 kind=Db 的 bound 模式有效）。设置后 exec_sql 只
    /// 针对该库；multi 模式下各连接用自身的默认库（或调用方传的 database 参数）。
    bound_database: Option<String>,
    /// 当前生效的 Bearer token。用 Mutex 包裹支持运行中更换（[`rotate_token`]）。
    token: Mutex<String>,
    /// sessionId -> 该 SSE 连接的 mpsc 发送端（旧 HTTP+SSE 传输用）。
    clients: Arc<Mutex<HashMap<String, SseSender>>>,
    /// sessionId -> 客户端名（initialize 的 clientInfo.name，两种传输共用）。
    ///
    /// 用于确认卡片与执行日志标注来源客户端（Cursor / Claude Desktop 等）；
    /// SSE 断开时随 [`SseCleanupGuard`] 清理。
    client_names: Arc<Mutex<HashMap<String, String>>>,
    /// Streamable HTTP 会话表：session_id -> 最近一次活动时间（spec 2025-03-26）。
    ///
    /// 生命周期（11-10 #31）：客户端带会话头的每次请求都刷新活动时间；空闲超过
    /// [`STREAMABLE_SESSION_TTL`] 的条目在下次登记时被清掉；客户端按规范发
    /// `DELETE /mcp` 时立即移除。
    streamable_sessions: Arc<Mutex<HashMap<String, std::time::Instant>>>,
    /// 服务停止信号：`stop_mcp_server` 通知后所有 SSE 流结束（关闭长连接）。
    sse_shutdown: Arc<tokio::sync::Notify>,
    /// 并发工具调用信号量：有界任务数（见 [`MAX_CONCURRENT_CALLS`]）。
    call_slots: Arc<Semaphore>,
    /// SSE 长连接数信号量：有界连接数（见 [`MAX_SSE_CLIENTS`]）。
    sse_slots: Arc<Semaphore>,
    /// 执行日志文件路径（None = 未开启日志）。
    log_path: Option<PathBuf>,
}

// ===========================================================================
// 路由：GET /sse
// ===========================================================================

/// SSE 连接建立。
///
/// 生成 sessionId，登记一个 mpsc 发送端到 clients map（供 POST 推送响应），
/// 先推一条 `event: endpoint` 事件告知客户端消息端点，随后把 mpsc 接收端转成
/// `Stream<Event>` 作为 SSE 响应体，保持长连接直到客户端断开、收到 None 或
/// 服务停止（[`SharedState::sse_shutdown`] 被触发）。
///
/// 客户端断开时（stream 被 drop），通过 [`SseCleanupGuard`] 自动从 clients map
/// 移除对应条目，防止内存泄漏。
async fn sse_handler(
    State(shared): State<Arc<SharedState>>,
    Query(q): Query<MessagesQuery>,
    headers: HeaderMap,
) -> Response {
    // token 校验（与 /messages 一致：Authorization 头或 ?token= 二选一）。
    // 不校验会导致未认证连接无限填充 clients 表。
    if !check_token(&shared, q.token.as_deref(), &headers) {
        log::warn!("[mcp] GET /sse token 校验失败");
        return StatusCode::UNAUTHORIZED.into_response();
    }

    // SSE 连接数上限：恶意客户端可低成本建立海量 SSE 长连接（每个连接
    // 占一个后台任务 + 一个 channel 缓冲），超限直接拒绝。
    let sse_permit = match shared.sse_slots.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            log::warn!(
                "[mcp] SSE 连接数已达上限（{}），拒绝新连接",
                MAX_SSE_CLIENTS
            );
            return (
                StatusCode::TOO_MANY_REQUESTS,
                format!("SSE 连接数已达上限（{}）", MAX_SSE_CLIENTS),
            )
                .into_response();
        }
    };

    let session_id = uuid::Uuid::new_v4().to_string();
    // 有界 channel：客户端不读时响应堆积被限制在 SSE_CHANNEL_CAPACITY 条内。
    let (tx, rx) = mpsc::channel::<String>(SSE_CHANNEL_CAPACITY);

    shared.clients.lock().insert(session_id.clone(), tx);

    log::info!("[mcp] SSE 客户端连接: {}", session_id);

    // 先推 endpoint 事件（告知客户端消息端点）。
    let endpoint_url = format!("/messages?sessionId={}", session_id);
    let initial = Some(Event::default().event("endpoint").data(endpoint_url));

    // cleanup guard：stream 被 drop 时（客户端断开）自动清理 clients map、
    // 客户端名表并释放连接名额。
    let cleanup = SseCleanupGuard {
        clients: shared.clients.clone(),
        client_names: shared.client_names.clone(),
        session_id: session_id.clone(),
        _sse_permit: sse_permit,
    };

    // 把 mpsc 接收端转成 Stream<Event>：先发 initial，再持续从 rx 取消息；
    // 同时监听服务停止信号，触发时结束流（否则 stop_mcp_server 的 graceful
    // shutdown 会被本长连接无限阻塞）。
    let shutdown = shared.sse_shutdown.clone();
    // FnMut 闭包 + async move：session_id 会被多次消费，闭包内每次调用先 clone
    // 一份（async move 会把引用到的变量按值捕获进协程，外层直接捕获会 move 错）。
    let sid_for_log = session_id.clone();
    let stream = stream::unfold(
        (initial, rx, cleanup, shutdown),
        move |(mut first, mut rx, cleanup, shutdown)| {
            let sid = sid_for_log.clone();
            async move {
                if let Some(ev) = first.take() {
                    return Some((
                        Ok::<_, std::convert::Infallible>(ev),
                        (first, rx, cleanup, shutdown),
                    ));
                }
                tokio::select! {
                    m = rx.recv() => match m {
                        Some(json_str) => {
                            // 每条消息作为一个 default-event 的 data 行。
                            let ev = Event::default().data(json_str);
                            Some((Ok::<_, std::convert::Infallible>(ev), (first, rx, cleanup, shutdown)))
                        }
                        None => None, // 发送端全部 drop → 结束流（cleanup 随 state 被 drop）。
                    },
                    _ = shutdown.notified() => {
                        // 服务停止：结束 SSE 流，让 graceful shutdown 能完成。
                        log::info!("[mcp] 服务停止，SSE 会话 {} 结束", sid);
                        None
                    }
                }
            }
        },
    );

    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(std::time::Duration::from_secs(15))
                .text("keepalive"),
        )
        .into_response()
}

/// SSE 连接断开时的清理守卫。
///
/// 当持有此结构体的 stream 被 drop（客户端断开连接或流结束），
/// 自动从 `clients` / `client_names` map 中移除对应的 session 条目，
/// 并释放 SSE 连接名额。
struct SseCleanupGuard {
    clients: Arc<Mutex<HashMap<String, SseSender>>>,
    client_names: Arc<Mutex<HashMap<String, String>>>,
    session_id: String,
    /// 持有 SSE 连接名额，drop 时自动归还（见 [`SharedState::sse_slots`]）。
    _sse_permit: tokio::sync::OwnedSemaphorePermit,
}

impl Drop for SseCleanupGuard {
    fn drop(&mut self) {
        self.clients.lock().remove(&self.session_id);
        self.client_names.lock().remove(&self.session_id);
        log::info!("[mcp] SSE 客户端断开，已清理会话: {}", self.session_id);
    }
}

// ===========================================================================
// 路由：POST /messages?sessionId=<id>
// ===========================================================================

/// POST 消息查询参数。
#[derive(Debug, Deserialize)]
struct MessagesQuery {
    /// 可选 token（与 Authorization 头二选一）。
    token: Option<String>,
    /// SSE endpoint 事件下发的端点是 `/messages?sessionId=<id>`（camelCase，
    /// MCP 客户端按原样回传）；alias 兼容两种拼写，缺一个则握手后所有
    /// POST 都因取不到会话 id 被 400 拒绝。
    #[serde(alias = "sessionId")]
    #[allow(dead_code)]
    session_id: Option<String>,
}

/// POST 消息处理。
///
/// 1. 校验 token。
/// 2. 取 sessionId 对应的 SSE 发送端。
/// 3. 解析 JSON-RPC 请求。
/// 4. 异步执行（exec_* 会阻塞等待人工确认），把响应 JSON 推到 SSE 流。
/// 5. 立即返回 202。
async fn messages_handler(
    State(shared): State<Arc<SharedState>>,
    Query(q): Query<MessagesQuery>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // 1. token 校验。
    if !check_token(&shared, q.token.as_deref(), &headers) {
        log::warn!("[mcp] POST /messages token 校验失败");
        return StatusCode::UNAUTHORIZED.into_response();
    }

    // 2. 解析 body 为 JSON-RPC 请求。
    let req: JsonRpcRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("JSON-RPC 请求解析失败: {}", e),
            )
                .into_response();
        }
    };

    // 3. 取 sessionId。
    let session_id = match &q.session_id {
        Some(s) => s.clone(),
        None => {
            // 有些客户端把 sessionId 放在 body 的 meta 里；这里简单要求 query 携带。
            return (
                StatusCode::BAD_REQUEST,
                "缺少 sessionId 查询参数".to_string(),
            )
                .into_response();
        }
    };

    // 4. 取 SSE 发送端。
    let tx = match shared.clients.lock().get(&session_id).cloned() {
        Some(t) => t,
        None => {
            return (
                StatusCode::NOT_FOUND,
                format!("未找到 SSE 会话 {}", session_id),
            )
                .into_response();
        }
    };

    // 4.5 解析客户端名：initialize 时登记 clientInfo.name，后续请求按会话查表。
    let client_name = if req.method == "initialize" {
        let name = client_name_from_initialize(&req.params);
        shared
            .client_names
            .lock()
            .insert(session_id.clone(), name.clone());
        name
    } else {
        shared
            .client_names
            .lock()
            .get(&session_id)
            .cloned()
            .unwrap_or_else(|| "unknown-client".into())
    };

    // 4.6 通知（无 id）：JSON-RPC 规定不得回应。此前通知会走到 dispatch 的「未知
    // 方法」分支，被回一条 id 为 null 的 -32601 错误，还白占一个并发许可。
    if is_notification(&req) {
        log::debug!(
            "[mcp] SSE 会话 {} 收到通知: {}（不回应）",
            session_id,
            req.method
        );
        return StatusCode::ACCEPTED.into_response();
    }

    // 5. 异步执行并推送响应（不阻塞 POST 响应）。
    // 并发信号量：每个调用最长可阻塞 5 分钟（等人工确认），无界 spawn 会被
    // 恶意客户端低成本打爆任务数；满时直接回 busy 错误。
    let shared_clone = shared.clone();
    let req_clone = req.clone();
    let slots = shared.call_slots.clone();
    let sid_for_log = session_id.clone();
    tokio::spawn(async move {
        let _permit = match slots.try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                let busy = JsonRpcResponse::error(
                    req_clone.id.clone(),
                    -32000,
                    &format!("服务繁忙，请稍后重试（并发调用数已达上限 {}）", MAX_CONCURRENT_CALLS),
                );
                // 超时兜底：客户端停止读取 SSE 时 channel 满会永久阻塞，
                // 未持有许可的任务也不能无限堆积。
                let _ = tokio::time::timeout(
                    SSE_SEND_TIMEOUT,
                    tx.send(serde_json::to_string(&busy).unwrap_or_default()),
                )
                .await;
                return;
            }
        };
        let Some(response) = dispatch(&shared_clone, &req_clone, &client_name).await else {
            // 通知已在入口处挡掉，正常到不了这里；到了也不回应。
            return;
        };
        let json_str = match serde_json::to_string(&response) {
            Ok(s) => s,
            Err(e) => {
                log::error!("[mcp] 序列化 JSON-RPC 响应失败: {}", e);
                return;
            }
        };
        // 有界 channel：客户端不读时此处阻塞而非无限堆积内存。
        //
        // 但必须有超时：持有 `call_slots` 许可的任务若永久阻塞在 send 上，许可
        // 永不释放（客户端冻结/SIGSTOP 但 TCP 未断时 channel 一直是满的）——
        // 16 个许可全部卡死后该 MCP 服务对所有客户端永久"繁忙"。超时即丢弃
        // 该响应（客户端已不读，重发无意义）并释放许可。
        match tokio::time::timeout(SSE_SEND_TIMEOUT, tx.send(json_str)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                log::warn!("[mcp] SSE 会话 {} 已断开，响应未送达", sid_for_log);
            }
            Err(_) => {
                log::warn!(
                    "[mcp] SSE 会话 {} 超过 {} 秒未读取响应（客户端可能已卡死），丢弃本次响应",
                    sid_for_log,
                    SSE_SEND_TIMEOUT.as_secs()
                );
            }
        }
    });

    StatusCode::ACCEPTED.into_response()
}

/// 校验 token：Authorization 头或 ?token= 二选一匹配。
///
/// 空 token 一律拒绝（fail-closed）：期望 token 为空时 `"" == ""` 恒真，
/// 任何带 `Authorization: Bearer `（空凭证）或 `?token=` 空值的请求都能
/// 通过认证——包括 auto 模式下的免确认命令执行。启动路径已校验非空，
/// 这里是配置被手工改坏时的最后一道防线。
///
/// 比较用常量时间实现（长度不同直接 false），避免逐字节短路泄露前缀。
fn check_token(shared: &SharedState, query_token: Option<&str>, headers: &HeaderMap) -> bool {
    // 每个请求都重新读取：运行中更换 token 后，旧 token 的下一个请求即被拒绝。
    let expected = shared.token.lock();
    let expected = expected.trim();
    if expected.is_empty() {
        return false;
    }
    if let Some(t) = query_token {
        return token_eq(t, expected);
    }
    if let Some(auth) = headers.get(axum::http::header::AUTHORIZATION) {
        if let Ok(s) = auth.to_str() {
            if let Some(rest) = s.strip_prefix("Bearer ") {
                return token_eq(rest, expected);
            }
            // 兼容直接传裸 token。
            return token_eq(s, expected);
        }
    }
    false
}

/// 常量时间字符串比较（长度差异直接返回 false）。
fn token_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ===========================================================================
// 路由：POST /mcp（Streamable HTTP，spec 2025-03-26）
// ===========================================================================

/// MCP Streamable HTTP 会话头名（spec 定义）。
const MCP_SESSION_ID: &str = "mcp-session-id";

/// Streamable HTTP 会话表条目的清理（纯函数，便于测试）。
///
/// 去掉空闲超过 `ttl` 的条目；仍超过 `max` 时按最久未活动依次淘汰。返回被移除的
/// session id，调用方据此同步清掉它们的客户端名。
///
/// 历史缺陷（11-10 #31）：会话只在 `initialize` 时登记、从不移除，攒到 1024 个就
/// 整张清空——连同仍在使用的会话的客户端名，确认卡片上的来源标注随之丢失。
fn prune_streamable_sessions(
    sessions: &mut HashMap<String, std::time::Instant>,
    now: std::time::Instant,
    ttl: std::time::Duration,
    max: usize,
) -> Vec<String> {
    // 按最久未活动在前排序：HashMap 的迭代顺序不确定，排序后结果可复现。
    let mut idle: Vec<(String, std::time::Instant)> = sessions
        .iter()
        .filter(|(_, last)| now.duration_since(**last) > ttl)
        .map(|(id, last)| (id.clone(), *last))
        .collect();
    idle.sort_by_key(|(_, last)| *last);
    let mut removed = Vec::with_capacity(idle.len());
    for (id, _) in idle {
        if sessions.remove(&id).is_some() {
            removed.push(id);
        }
    }
    while sessions.len() > max {
        let oldest = sessions
            .iter()
            .min_by_key(|(_, last)| **last)
            .map(|(id, _)| id.clone());
        match oldest {
            Some(id) if sessions.remove(&id).is_some() => removed.push(id),
            _ => break,
        }
    }
    removed
}

/// 记一次 Streamable HTTP 会话活动：新会话登记、已有会话刷新时间，并顺带清理
/// 过期与超额的旧会话（它们的客户端名一并清掉）。
fn touch_streamable_session(shared: &SharedState, session_id: &str) {
    let now = std::time::Instant::now();
    let expired = {
        let mut sessions = shared.streamable_sessions.lock();
        sessions.insert(session_id.to_string(), now);
        prune_streamable_sessions(
            &mut sessions,
            now,
            STREAMABLE_SESSION_TTL,
            STREAMABLE_SESSION_MAX,
        )
    };
    // 不在持有会话表锁时去拿 client_names 的锁，避免和别处形成相反的加锁顺序。
    if !expired.is_empty() {
        let mut names = shared.client_names.lock();
        for id in &expired {
            names.remove(id);
        }
        log::info!(
            "[mcp] 清理了 {} 个过期/闲置的 Streamable HTTP 会话",
            expired.len()
        );
    }
}

/// Streamable HTTP 传输处理器（当前主流 MCP 客户端：Cursor、Claude Desktop 新版、ZCode）。
///
/// 协议要点（spec 2025-03-26）：
/// - 客户端 POST JSON-RPC 到单一 `/mcp` 端点。
/// - `initialize` 请求：服务端生成 session，在响应头 `mcp-session-id` 返回。
/// - 后续请求：客户端应携带 `mcp-session-id` 头（宽松处理：缺失也放行）。
/// - 通知（无 id 字段，如 `notifications/initialized`）：返回 202，无 body。
/// - 普通请求：返回 `application/json`，body 为 JSON-RPC 响应。
/// - `DELETE /mcp`（带 `mcp-session-id`）：结束会话，见 [`mcp_delete_handler`]。
async fn mcp_handler(
    State(shared): State<Arc<SharedState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // 1. token 校验（仅 Bearer 头；Streamable HTTP 不用 ?token= 查询参数）。
    if !check_token(&shared, None, &headers) {
        log::warn!("[mcp] POST /mcp token 校验失败");
        return StatusCode::UNAUTHORIZED.into_response();
    }

    // 2. 解析 JSON-RPC 请求。
    let req: JsonRpcRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("JSON-RPC 请求解析失败: {}", e),
            )
                .into_response();
        }
    };

    // 3. initialize：生成 session，响应头带 mcp-session-id；登记 clientInfo.name。
    if req.method == "initialize" {
        let session_id = uuid::Uuid::new_v4().to_string();
        // 登记会话（顺带清理过期与超额的旧会话），再记客户端名。
        touch_streamable_session(&shared, &session_id);
        let client_name = client_name_from_initialize(&req.params);
        shared
            .client_names
            .lock()
            .insert(session_id.clone(), client_name.clone());
        log::info!(
            "[mcp] Streamable HTTP 客户端初始化: session={} client={}",
            session_id,
            client_name
        );

        // 并发信号量：dispatch（tools/call 等）最长可阻塞 5 分钟，超限直接拒绝。
        let permit = match shared.call_slots.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    format!("服务繁忙，请稍后重试（并发调用数已达上限 {}）", MAX_CONCURRENT_CALLS),
                )
                    .into_response();
            }
        };
        let response = dispatch(&shared, &req, &client_name).await;
        drop(permit);
        let Some(response) = response else {
            // 没有 id 的 initialize 是通知，不得回应。
            return accepted_no_body(Some(&session_id));
        };
        let json_body = serde_json::to_string(&response).unwrap_or_else(|_| "{}".into());
        let mut resp = (StatusCode::OK, json_body).into_response();
        resp.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        resp.headers_mut().insert(
            axum::http::HeaderName::from_static(MCP_SESSION_ID),
            session_id.parse().unwrap(),
        );
        return resp;
    }

    // 4. 通知（无 id 字段，如 notifications/initialized）：不回应，返回 202、无 body。
    if is_notification(&req) {
        log::debug!("[mcp] 收到通知: {}（不回应）", req.method);
        return accepted_no_body(None);
    }

    // 5. 普通请求：宽松校验 mcp-session-id（缺失/未知也放行，兼容不规范客户端）。
    // 按会话查客户端名（initialize 时登记），确认卡片与日志标注来源。
    let mut client_name = "unknown-client".to_string();
    if let Some(sid) = headers.get(MCP_SESSION_ID) {
        if let Ok(s) = sid.to_str() {
            let known = shared.streamable_sessions.lock().contains_key(s);
            if !known {
                log::warn!("[mcp] 未知 mcp-session-id: {}（宽松放行）", s);
            }
            // 带会话头的请求是一次活动：刷新保留时间。
            if known {
                touch_streamable_session(&shared, s);
            }
            if let Some(name) = shared.client_names.lock().get(s).cloned() {
                client_name = name;
            }
        }
    }

    // 6. 执行并返回 application/json。
    // 并发信号量：与 initialize 分支一致，tools/call 最长阻塞 5 分钟（等人工确认），
    // 超限直接返回 429，避免无界并发任务。
    let permit = match shared.call_slots.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                format!("服务繁忙，请稍后重试（并发调用数已达上限 {}）", MAX_CONCURRENT_CALLS),
            )
                .into_response();
        }
    };
    let Some(response) = dispatch(&shared, &req, &client_name).await else {
        drop(permit);
        return accepted_no_body(None);
    };
    drop(permit);
    let json_body = serde_json::to_string(&response).unwrap_or_else(|_| "{}".into());
    let mut resp = (StatusCode::OK, json_body).into_response();
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        "application/json".parse().unwrap(),
    );
    resp
}

/// `DELETE /mcp`：客户端按 Streamable HTTP 规范结束会话。立即移除会话表条目和
/// 客户端名，返回 200（不带 `mcp-session-id` 头时按规范回 400）。
async fn mcp_delete_handler(State(shared): State<Arc<SharedState>>, headers: HeaderMap) -> Response {
    if !check_token(&shared, None, &headers) {
        log::warn!("[mcp] DELETE /mcp token 校验失败");
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(session_id) = headers
        .get(MCP_SESSION_ID)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let was_known = shared.streamable_sessions.lock().remove(&session_id).is_some();
    shared.client_names.lock().remove(&session_id);
    log::info!(
        "[mcp] Streamable HTTP 会话结束: session={}（{}）",
        session_id,
        if was_known { "已登记" } else { "未知会话" }
    );
    StatusCode::OK.into_response()
}

/// 纯通知的应答：202 Accepted、无响应体（Streamable HTTP 传输规范）。
/// `session_id` 给出时带上 `mcp-session-id` 头。
fn accepted_no_body(session_id: Option<&str>) -> Response {
    let mut resp = StatusCode::ACCEPTED.into_response();
    if let Some(sid) = session_id {
        if let Ok(value) = sid.parse() {
            resp.headers_mut()
                .insert(axum::http::HeaderName::from_static(MCP_SESSION_ID), value);
        }
    }
    resp
}

// ===========================================================================
// JSON-RPC 分派
// ===========================================================================

/// 这条消息是不是通知（没有 id，或 id 为 null）。
///
/// JSON-RPC 规定通知一律不得回应——包括未知方法的通知。两种传输在入口处和
/// [`dispatch`] 里各判一次：入口处挡掉可以不占并发许可。
fn is_notification(req: &JsonRpcRequest) -> bool {
    req.id.is_null()
}

/// 分派入口：通知返回 [`None`]（调用方不得回应），请求交给 [`dispatch_request`]。
async fn dispatch(
    shared: &Arc<SharedState>,
    req: &JsonRpcRequest,
    client_name: &str,
) -> Option<JsonRpcResponse> {
    if is_notification(req) {
        log::debug!("[mcp] 收到通知，不回应: {}", req.method);
        return None;
    }
    Some(dispatch_request(shared, req, client_name).await)
}

/// 分派 JSON-RPC 请求到对应方法，构造响应。
///
/// - `initialize`：返回协议版本、capabilities、serverInfo。
/// - `ping`：返回空结果（MCP 规定的存活探测）。
/// - `tools/list`：返回该实例的工具定义（本地技能开放时另含 list_skills / load_skill）。
/// - `tools/call`：执行工具（list_* 直接；exec_* 经人工确认）。
/// - `resources/list` / `resources/templates/list` / `resources/read`、`prompts/list` /
///   `prompts/get`：本地技能的资源与提示词（见 [`crate::mcp::skills`]）。
/// - 其它方法：返回 method not found 错误。
///
/// 只处理请求（带 id）；通知由 [`dispatch`] 拦下。
///
/// `client_name` 是发起请求的 MCP 客户端名（initialize 的 clientInfo.name，
/// 由传输层按会话解析），用于确认卡片与执行日志标注来源。
async fn dispatch_request(
    shared: &Arc<SharedState>,
    req: &JsonRpcRequest,
    client_name: &str,
) -> JsonRpcResponse {
    match req.method.as_str() {
        "ping" => JsonRpcResponse::success(req.id.clone(), json!({})),
        "initialize" => {
            let mut capabilities = json!({ "tools": {} });
            // 本地技能（见 mcp::skills）：开放时声明资源 / 提示词能力，并在
            // instructions 里告诉客户端模型先查技能目录。
            let instructions = if skills::exposes(shared.kind) {
                capabilities["resources"] = json!({});
                capabilities["prompts"] = json!({});
                skills::instructions(&shared.state).await
            } else {
                None
            };
            let mut result = json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": capabilities,
                "serverInfo": {
                    "name": "x-term",
                    "version": "0.1.0"
                }
            });
            if let Some(instructions) = instructions {
                result["instructions"] = Value::String(instructions);
            }
            JsonRpcResponse::success(req.id.clone(), result)
        }
        "tools/list" => {
            // 多机 / 多会话模式：授权目标清单现算（热切换后立即反映新集合），驱动
            // target 枚举。宽松解析：个别目标被删除时跳过（其余照常暴露）。
            let multi_mode = shared.resource_mode == "multi";
            let machines = if shared.kind == McpKind::Ssh && multi_mode {
                exec::multi_machines_lenient(
                    &shared.state,
                    &shared.bound_resource_ids.lock(),
                    false,
                )
                .map(|(ms, _)| ms)
                .unwrap_or_default()
            } else {
                Vec::new()
            };
            let databases = if shared.kind == McpKind::Db && multi_mode {
                load_multi_databases(shared).unwrap_or_default()
            } else {
                Vec::new()
            };
            // File MCP：工具描述里的路径写法随绑定账号的协议而异（账号已删除则为 None）。
            let bound_account_kind = if shared.kind == McpKind::File {
                exec::account_kind_by_id(&shared.state, &shared.bound_resource_id.lock())
            } else {
                None
            };
            let defs = tools::tool_defs(
                shared.kind,
                &shared.resource_mode,
                &shared.bound_source.lock(),
                shared.bound_database.as_deref(),
                &machines,
                &databases,
                bound_account_kind.as_deref(),
            );
            // 本地技能工具与 kind / 资源模式无关，追加在实例自身的工具后面
            // （堡垒机模式下同样提供）。
            let mut defs = defs;
            if skills::exposes(shared.kind) {
                defs.extend(skills::tool_defs());
            }
            JsonRpcResponse::success(req.id.clone(), json!({ "tools": defs }))
        }
        "tools/call" => {
            let (name, arguments) = match parse_call_params(&req.params) {
                Ok(v) => v,
                Err(e) => {
                    return JsonRpcResponse::error(
                        req.id.clone(),
                        -32602,
                        &format!("无效的 tools/call 参数: {}", e),
                    );
                }
            };
            let content = handle_tool_call(shared, &name, &arguments, client_name).await;
            JsonRpcResponse::success(req.id.clone(), content)
        }
        // 本地技能的资源 / 提示词（见 mcp::skills）：同样把本地文件读给外部客户端，
        // 统一经 skills_rpc 留痕。
        "resources/list" => {
            let state = &shared.state;
            skills_rpc(
                shared,
                req,
                client_name,
                "[只读] 列出技能资源".to_string(),
                async move {
                    skills::resources_list(state)
                        .await
                        .map(|resources| json!({ "resources": resources }))
                },
            )
            .await
        }
        "resources/templates/list" => skills_rpc(
            shared,
            req,
            client_name,
            "[只读] 列出技能资源模板".to_string(),
            async { Ok(json!({ "resourceTemplates": skills::resource_templates() })) },
        )
        .await,
        "resources/read" => {
            let uri = req
                .params
                .as_ref()
                .and_then(|p| p.get("uri"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let state = &shared.state;
            skills_rpc(
                shared,
                req,
                client_name,
                format!("[只读] 读取技能资源: {}", uri.chars().take(300).collect::<String>()),
                async move { skills::resources_read(state, &uri).await },
            )
            .await
        }
        "prompts/list" => {
            let state = &shared.state;
            skills_rpc(
                shared,
                req,
                client_name,
                "[只读] 列出技能提示词".to_string(),
                async move {
                    skills::prompts_list(state)
                        .await
                        .map(|prompts| json!({ "prompts": prompts }))
                },
            )
            .await
        }
        "prompts/get" => {
            let name = req
                .params
                .as_ref()
                .and_then(|p| p.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let state = &shared.state;
            skills_rpc(
                shared,
                req,
                client_name,
                format!("[只读] 取技能提示词: {}", name.chars().take(100).collect::<String>()),
                async move { skills::prompts_get(state, &name).await },
            )
            .await
        }
        other => JsonRpcResponse::error(req.id.clone(), -32601, &format!("未知方法: {}", other)),
    }
}

/// 从 initialize 请求参数解析客户端名（`params.clientInfo.name`）。
///
/// MCP 规范要求客户端在 initialize 中自报 clientInfo（如 "cursor" /
/// "claude-ai"/ "cline"）；缺失时回退 "unknown-client"。
fn client_name_from_initialize(params: &Option<Value>) -> String {
    params
        .as_ref()
        .and_then(|p| p.get("clientInfo"))
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown-client")
        .to_string()
}

/// 解析 tools/call 的 params：取 name 和 arguments。
fn parse_call_params(params: &Option<Value>) -> Result<(String, Value), String> {
    let p = params.as_ref().ok_or("params 为空")?;
    let name = p
        .get("name")
        .and_then(Value::as_str)
        .ok_or("缺少 name")?
        .to_string();
    let arguments = p
        .get("arguments")
        .cloned()
        .unwrap_or(Value::Object(serde_json::Map::new()));
    Ok((name, arguments))
}

/// 本地技能的资源 / 提示词方法（`resources/*`、`prompts/*`，见 [`crate::mcp::skills`]）。
///
/// 不是工具调用，但同样把本地文件读给了外部客户端：
/// - 实例未开放本地技能时按「方法不存在」回应（与 `initialize` 里不声明这两项能力一致）；
/// - 成功与失败都照常进执行日志与审计（`tool_name` 记方法名，输出取回给客户端的正文）；
/// - 失败按「资源 / 提示词不存在」回 JSON-RPC 错误，说明里带原因。
async fn skills_rpc<F>(
    shared: &Arc<SharedState>,
    req: &JsonRpcRequest,
    client_name: &str,
    detail: String,
    fut: F,
) -> JsonRpcResponse
where
    F: std::future::Future<Output = Result<Value, String>> + Send,
{
    if !skills::exposes(shared.kind) {
        return JsonRpcResponse::error(
            req.id.clone(),
            -32601,
            &format!("未知方法: {}", req.method),
        );
    }
    let started = std::time::Instant::now();
    let res = fut.await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    // 沿用工具执行的记录形态：审计输出取回给客户端的正文（清单类只记条数）。
    let as_text = res
        .as_ref()
        .map(skills::audit_output)
        .map_err(|e| AppError::InvalidInput(e.clone()));
    log_execution(
        shared,
        client_name,
        &req.method,
        crate::audit::approval::AUTO,
        "本地技能",
        &detail,
        &Value::Null,
        &as_text,
        elapsed_ms,
    );
    match res {
        Ok(result) => JsonRpcResponse::success(req.id.clone(), result),
        Err(message) => JsonRpcResponse::error(req.id.clone(), skills::RPC_NOT_FOUND, &message),
    }
}

/// 执行一个工具调用，返回 MCP `tools/call` 的 result 内容。
///
/// `result` 形如 `{content: [{type:"text", text:"..."}], isError: bool}`。
///
/// 按 `shared.kind` 分派到该实例的工具（工具集合见 [`tools::kind_supports_tool`]）。
/// 目标资源由模式决定：
/// - bound 模式：`shared.bound_resource_id`（用户在页面手动绑定），不从 arguments 读
///   连接名——外部客户端只需传 command / sql。
/// - client 模式：目标与凭据从 arguments 解析（host/port/username/password），
///   确认请求中的参数副本会剔除 password（防明文出现在前端浮层/事件）。
/// - multi 模式：按 arguments 的 target 在授权集合内路由（SSH / DB）。
///
/// 写操作在手动 / 白名单 / 自动模式下经人工确认，「完全访问」下自动执行；
/// `client_name` 用于确认卡片与日志标注来源客户端。
async fn handle_tool_call(
    shared: &Arc<SharedState>,
    name: &str,
    arguments: &Value,
    client_name: &str,
) -> Value {
    // 校验：工具名必须在该实例 kind 允许的工具集合内。
    if !tools::kind_supports_tool(shared.kind, name) {
        return tool_text_result(Err(AppError::InvalidInput(format!(
            "{} 不提供工具 `{}`",
            shared.kind.label(),
            name
        ))));
    }

    // 本地技能工具（list_skills / load_skill）：不依赖绑定目标、与资源模式无关，
    // 只读免确认。放在堡垒机反向守卫之前——堡垒机模式下同样可用。实例关掉了
    // 「暴露本地技能」时拒绝（客户端可能还缓存着旧的工具列表）。
    if tools::is_skill_tool(name) {
        if !skills::exposes(shared.kind) {
            return tool_text_result(Err(AppError::InvalidInput(format!(
                "{} 未开放本地技能（可在 X-Term 的 MCP 页开启）",
                shared.kind.label()
            ))));
        }
        let started = std::time::Instant::now();
        let res = skills::call_tool(&shared.state, name, arguments).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        log_execution(
            shared,
            client_name,
            name,
            crate::audit::approval::AUTO,
            "本地技能",
            &format!("[只读] {}", tools::readonly_detail(name, arguments)),
            arguments,
            &res,
            elapsed_ms,
        );
        return tool_text_result(res);
    }

    // 堡垒机工具仅在堡垒机模式（启动时固化）下提供。
    if name.starts_with("bastion_") && shared.resource_mode != "bastion" {
        return tool_text_result(Err(AppError::InvalidInput(
            "堡垒机工具仅在 SSH MCP 的「堡垒机模式」下可用（切换模式需重启服务）".into(),
        )));
    }

    // 反向守卫：堡垒机模式只允许 bastion_* 工具。
    // 若放行 exec_ssh / 文件三件套，resolve_target 会解析成绑定的堡垒机会话配置，
    // 命令将**直接落在堡垒机服务器本机**执行，绕过"先进资产主机"的会话模型。
    // tools/list 虽不暴露它们，但客户端可能缓存旧 schema 或自定义调用，故显式拒绝。
    if shared.resource_mode == "bastion" && !name.starts_with("bastion_") {
        return tool_text_result(Err(AppError::InvalidInput(format!(
            "SSH MCP 当前为「堡垒机模式」，只能使用 bastion_* 会话工具（`{}` 不可用）。\
请先用 bastion_create_session 进入资产主机，再用 bastion_session_exec 在该主机执行命令",
            name
        ))));
    }

    // 只读工具（list_files / list_machines / list_databases / bastion_list_*）跳过
    // 人工确认，直接执行。
    if tools::is_readonly_tool(name) {
        // list_machines（多机模式专用）：无 target 参数、无需解析执行目标，
        // 直接返回授权机器清单（非 multi 模式调用则拒绝，防越权枚举）。
        if name == "list_machines" {
            if shared.kind != McpKind::Ssh || shared.resource_mode != "multi" {
                return tool_text_result(Err(AppError::InvalidInput(
                    "list_machines 仅在多机模式下可用".into(),
                )));
            }
            let machines =
                exec::multi_machines_lenient(&shared.state, &shared.bound_resource_ids.lock(), false)
                    .map(|(ms, _)| ms);
            let res = machines.map(|ms| tools::format_machines(&ms));
            log_execution(
                shared,
                client_name,
                name,
                crate::audit::approval::AUTO,
                "多机模式",
                "[只读] 列出授权机器清单",
                arguments,
                &res,
                0,
            );
            return tool_text_result(res);
        }
        // list_databases（多会话模式专用）：同理，返回授权数据库连接清单（含只读标记）。
        if name == "list_databases" {
            if shared.kind != McpKind::Db || shared.resource_mode != "multi" {
                return tool_text_result(Err(AppError::InvalidInput(
                    "list_databases 仅在多会话模式下可用".into(),
                )));
            }
            let res = load_multi_databases(shared).map(|ds| tools::format_databases(&ds));
            log_execution(
                shared,
                client_name,
                name,
                crate::audit::approval::AUTO,
                "多会话模式",
                "[只读] 列出授权数据库连接清单",
                arguments,
                &res,
                0,
            );
            return tool_text_result(res);
        }
        // bastion_list_sessions（堡垒机模式专用）：直接返回活跃会话清单。
        if name == "bastion_list_sessions" {
            let res: AppResult<String> = Ok(bastion::list_sessions().await);
            log_execution(
                shared,
                client_name,
                name,
                crate::audit::approval::AUTO,
                "堡垒机",
                "[只读] 列出堡垒机会话",
                arguments,
                &res,
                0,
            );
            return tool_text_result(res);
        }
        log::info!(
            "[mcp] {} 只读工具 `{}` 直接执行（目标: {}）",
            shared.kind.label(),
            name,
            resolve_target_display(shared, arguments)
        );
        let target = match resolve_target(shared, arguments) {
            Ok(t) => t,
            Err(e) => return tool_text_result(Err(e)),
        };
        let started = std::time::Instant::now();
        let res = run_target(shared, name, &target, arguments).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        log_execution(
            shared,
            client_name,
            name,
            crate::audit::approval::AUTO,
            &target.display_name(),
            &format!(
                "[只读] {} | {}",
                target.display_name(),
                tools::readonly_detail(name, arguments)
            ),
            arguments,
            &res,
            elapsed_ms,
        );
        return tool_text_result(res);
    }

    // 解析本次调用的执行目标（bound：绑定资源；client：参数直连；multi：按 target 路由）。
    let target = match resolve_target(shared, arguments) {
        Ok(t) => t,
        Err(e) => return tool_text_result(Err(e)),
    };
    let resource_name = target.display_name();

    // 执行内容原文（记录到日志，按工具名提取关键字段，不含密码）。
    //
    // 落盘前截断：SQL/命令可能含明文敏感值（INSERT/UPDATE 的字面量、命令参数
    // 里的密码），全文留存于 mcp-*.log 属数据泄漏。exec.rs 的 log::info 已按
    // 200 字符截断，这里保持一致（日志文件按启动新建、无轮转，长期累积）。
    let exec_detail =
        crate::mcp::exec::truncate_log(&tools::exec_detail_for(name, arguments), 200);

    // 多会话单连接只读守卫（硬拦截，优先级高于所有运行模式——manual / whitelist / auto
    // / full
    // 均不可绕过，且拦截在弹窗前，不打扰用户确认必然失败的写请求）。
    let block_readonly = |reason: String| {
        append_log(
            &shared.log_path,
            &format!(
                "[{}] {} | [只读拦截] {} | {} | BLOCKED: {}",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                name,
                resource_name,
                exec_detail,
                reason,
            ),
        );
        audit_mcp_not_executed(
            shared,
            client_name,
            name,
            &resource_name,
            &format!("[只读拦截] {name} | {resource_name} | {reason}"),
            arguments,
            crate::audit::approval::BLOCKED,
        );
        tool_text_result(Err(AppError::Auth(reason)))
    };
    if let Some(reason) = enforce_db_readonly(shared, name, &target, arguments) {
        return block_readonly(reason);
    }

    // 运行模式判定（与 AI 助手的执行模式语义一致）：
    // - manual：人工确认；
    // - auto：全部自动执行（配置默认值）；
    // - whitelist：白名单内自动放行（SSH=命令白名单、DB=只读 SQL），其余确认；
    // - full：完全访问，全部自动执行（含下面的文件工具）。
    // 例外：文件工具（upload_file / download_file / bastion_upload_file /
    // bastion_download_file）读写**本机任意路径**（localPath 不设沙箱是功能刚需
    // ——外部客户端要把本机任意文件上传到 S3/SFTP/目标主机），manual / whitelist /
    // auto 下必须人工确认；full 模式按用户显式选择放行（风险由用户承担）。
    // DB 的 SQL 文件工具（export_sql / source_sql）同理：一个写本机文件、一个读
    // 本机文件并执行其中的全部 SQL，同样只在 full 模式下自动执行。
    let mode = run_mode_of(shared.kind);
    let is_local_file_tool = matches!(
        name,
        "upload_file"
            | "download_file"
            | "bastion_upload_file"
            | "bastion_download_file"
            | "export_sql"
            | "source_sql"
    );
    let whitelist_hit = mode == "whitelist"
        && !is_local_file_tool
        && tools::is_whitelist_auto(&shared.state, name, arguments);
    let auto_run = match mode.as_str() {
        "full" => true,
        "auto" => !is_local_file_tool,
        _ => whitelist_hit,
    };
    if auto_run {
        let tag = match mode.as_str() {
            "full" => "完全访问放行",
            "whitelist" if whitelist_hit => "白名单放行",
            _ => "自动放行",
        };
        log::info!(
            "[mcp] {} {}，直接执行（目标: {}）",
            shared.kind.label(),
            tag,
            resource_name
        );
        let started = std::time::Instant::now();
        let res = run_target(shared, name, &target, arguments).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        log_execution(
            shared,
            client_name,
            name,
            crate::audit::approval::AUTO,
            &resource_name,
            &format!("[{}] {} | {}", tag, resource_name, exec_detail),
            arguments,
            &res,
            elapsed_ms,
        );
        return tool_text_result(res);
    }

    // 人工确认流程（默认路径）。
    let mut description = tools::describe_tool(shared.kind, name, arguments, &resource_name);
    let mut dangerous = false;
    let mut danger_hint: Option<String> = None;
    // DB MCP `source_sql` 审批前本地预检：把文件大小、语句数、高危语句预览放进
    // 用户看到的确认弹窗里（绝不在审批前提前把读文件报错返给外部 AI）。
    if shared.kind == McpKind::Db && name == "source_sql" {
        let local_path = arguments
            .get("localPath")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let db_kind = match &target {
            ResolvedTarget::Bound { resource_id, .. } => {
                exec::profile_kind_by_id(&shared.state, resource_id)
            }
            ResolvedTarget::Direct { .. } => exec::arg_db_kind(arguments),
            ResolvedTarget::Terminal { .. } => "mysql".to_string(),
        };
        if let Ok(precheck) = tokio::task::spawn_blocking(move || {
            tools::precheck_source_sql(&local_path, &db_kind)
        })
        .await
        {
            description.push('\n');
            description.push_str(&precheck.summary);
            dangerous = precheck.dangerous;
            danger_hint = precheck.danger_hint;
        }
    }
    // client 模式：确认请求的参数副本剔除 password，避免明文密码出现在前端浮层/事件。
    let approval_args = redact_arguments(shared, arguments);
    let approval = ApprovalRequest {
        request_id: uuid::Uuid::new_v4().to_string(),
        kind: shared.kind,
        tool_name: name.into(),
        arguments: approval_args,
        description,
        client_name: client_name.to_string(),
        resource_name: resource_name.clone(),
        dangerous,
        danger_hint,
    };

    match shared
        .approval_registry()
        .request_approval(approval, &shared.app)
        .await
    {
        Ok(true) => {
            // 执行前复检只读标记：防止审批等待期间用户把该连接切换成了只读。
            if let Some(reason) = enforce_db_readonly(shared, name, &target, arguments) {
                return block_readonly(reason);
            }
            let started = std::time::Instant::now();
            let res = run_target(shared, name, &target, arguments).await;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            log_execution(
                shared,
                client_name,
                name,
                crate::audit::approval::MANUAL,
                &resource_name,
                &format!("[已确认] {} | {}", resource_name, exec_detail),
                arguments,
                &res,
                elapsed_ms,
            );
            tool_text_result(res)
        }
        Ok(false) => {
            append_log(
                &shared.log_path,
                &format!(
                    "[{}] {} | [用户拒绝] {} | {} | REJECTED",
                    chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                    name,
                    resource_name,
                    exec_detail,
                ),
            );
            audit_mcp_not_executed(
                shared,
                client_name,
                name,
                &resource_name,
                &format!("[用户拒绝] {name} | {resource_name} | {exec_detail}"),
                arguments,
                crate::audit::approval::REJECTED,
            );
            tool_text_result(Err(AppError::Auth("用户拒绝了执行请求".into())))
        }
        Err(e) => {
            // 审批请求没能发给前端（极少见）：调用没有执行，同样留痕。
            audit_mcp_not_executed(
                shared,
                client_name,
                name,
                &resource_name,
                &format!("[未执行] {name} | {resource_name} | {e}"),
                arguments,
                crate::audit::approval::CANCELLED,
            );
            tool_text_result(Err(e))
        }
    }
}

// ===========================================================================
// 执行目标解析（bound / client 双模式）
// ===========================================================================

/// 本次工具调用的执行目标。
#[derive(Debug)]
enum ResolvedTarget {
    /// 绑定模式：本地资源 id（SSH 会话 / DB profile）。
    Bound {
        resource_id: String,
        display: String,
    },
    /// 终端标签页绑定模式：命令写入该终端 PTY 执行（支持跳板嵌套）。
    Terminal {
        instance_id: String,
        display: String,
    },
    /// 客户端直连模式：目标与凭据全部来自工具参数。
    Direct {
        host: String,
        port: u16,
        username: String,
        password: String,
        display: String,
    },
}

impl ResolvedTarget {
    /// 展示名：bound 为资源名，terminal 为终端名，client 为 `user@host:port`
    /// （供确认浮层/日志标注来源）。
    fn display_name(&self) -> String {
        match self {
            ResolvedTarget::Bound { display, .. }
            | ResolvedTarget::Terminal { display, .. }
            | ResolvedTarget::Direct { display, .. } => display.clone(),
        }
    }
}

/// 解析本次调用的执行目标。
///
/// - bound 模式：校验绑定资源非空，展示名为资源名（找不到时回退占位）。
/// - client 模式：从工具参数解析 host/port/username/password（password 必填，
///   仅本次调用使用），展示名为 `user@host:port`。
/// - multi 模式（SSH / DB）：按工具参数 target 在授权集合内路由，越权 / 缺失
///   target 报错并回显可用清单（模型可自行纠正）。
fn resolve_target(shared: &SharedState, arguments: &Value) -> Result<ResolvedTarget, AppError> {
    let client_mode = shared.resource_mode == "client";
    match shared.kind {
        McpKind::Ssh if client_mode => {
            let host = exec::arg_host(arguments)?;
            let port = exec::arg_port(arguments)?;
            let username = exec::arg_username(arguments)?;
            let password = exec::arg_password(arguments)?;
            Ok(ResolvedTarget::Direct {
                display: format!("{}@{}:{}", username, host, port),
                host,
                port,
                username,
                password,
            })
        }
        McpKind::Ssh => {
            // 堡垒机模式：目标统一为绑定的堡垒机会话配置（各 bastion_* 工具再按
            // 参数 sessionId 在堡垒机会话表内路由，不走 multi/terminal 分支）。
            if shared.resource_mode == "bastion" {
                let resource_id = shared.bound_resource_id.lock().clone();
                if resource_id.is_empty() {
                    return Err(AppError::InvalidInput(
                        "SSH MCP 未绑定堡垒机会话配置，请先在 X-Term 的 MCP 页面绑定".into(),
                    ));
                }
                let display = exec::session_name_by_id(&shared.state, &resource_id);
                return Ok(ResolvedTarget::Bound {
                    resource_id,
                    display,
                });
            }
            // 多机模式：从工具参数 target（展示名）在授权集合内路由。
            // 不在集合内 / 缺失 target 都报错并回显可用清单（模型可自行纠正）。
            // 宽松解析：个别会话被删除时跳过（其余机器照常可用）。
            if shared.resource_mode == "multi" {
                let ids = shared.bound_resource_ids.lock().clone();
                if ids.is_empty() {
                    return Err(AppError::Config(
                        "多机模式未勾选任何机器：请先在 X-Term 的 MCP 页面勾选".into(),
                    ));
                }
                let (machines, _) = exec::multi_machines_lenient(&shared.state, &ids, false)?;
                let target = arguments
                    .get("target")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if target.is_empty() {
                    return Err(AppError::InvalidInput(format!(
                        "多机模式必须传 target 参数指定目标机器。可用目标：{}",
                        machines
                            .iter()
                            .map(|m| m.display_name.as_str())
                            .collect::<Vec<_>>()
                            .join("、")
                    )));
                }
                let m = exec::multi_resolve(&machines, target)?;
                return Ok(ResolvedTarget::Bound {
                    resource_id: m.id.clone(),
                    display: m.display_name.clone(),
                });
            }
            // 终端标签页绑定：命令写入该终端 PTY 执行（支持 A→B→C 跳板嵌套）。
            if shared.bound_source.lock().as_str() == "terminal" {
                let instance_id = shared.bound_resource_id.lock().clone();
                if instance_id.is_empty() {
                    return Err(AppError::InvalidInput(format!(
                        "{} 未绑定终端标签页",
                        shared.kind.label()
                    )));
                }
                let display = exec::terminal_display_name(&shared.state, &instance_id);
                Ok(ResolvedTarget::Terminal {
                    instance_id,
                    display,
                })
            } else {
                if shared.bound_resource_id.lock().is_empty() {
                    return Err(AppError::InvalidInput(format!(
                        "{} 未绑定资源",
                        shared.kind.label()
                    )));
                }
                let resource_id = shared.bound_resource_id.lock().clone();
                let display = exec::session_name_by_id(&shared.state, &resource_id);
                Ok(ResolvedTarget::Bound {
                    resource_id,
                    display,
                })
            }
        }
        McpKind::Db if client_mode => {
            let host = exec::arg_host(arguments)?;
            // port 省略时按方言缺省（工具 schema 描述声明 MySQL 3306 /
            // PostgreSQL 5432）：沿用 SSH 语义的 22 会让信任描述而省略
            // port 的调用必然连接失败。
            let default_port = if exec::arg_db_kind(arguments) == "postgres" {
                5432
            } else {
                3306
            };
            let port = exec::arg_port_with_default(arguments, default_port)?;
            let username = exec::arg_username(arguments)?;
            let password = exec::arg_password(arguments)?;
            Ok(ResolvedTarget::Direct {
                display: format!("{}@{}:{}", username, host, port),
                host,
                port,
                username,
                password,
            })
        }
        // 多会话模式：从工具参数 target（展示名）在勾选的连接集合内路由。
        // 不在集合内 / 缺失 target 都报错并回显可用清单（模型可自行纠正）。
        // 宽松解析：个别连接被删除时跳过（其余连接照常可用）。
        McpKind::Db if shared.resource_mode == "multi" => {
            let ids = shared.bound_resource_ids.lock().clone();
            if ids.is_empty() {
                return Err(AppError::Config(
                    "多会话模式未勾选任何数据库连接：请先在 X-Term 的 MCP 页面勾选".into(),
                ));
            }
            let (databases, _) = exec::multi_databases_lenient(&shared.state, &ids, false)?;
            let target = arguments
                .get("target")
                .and_then(Value::as_str)
                .unwrap_or("");
            if target.is_empty() {
                return Err(AppError::InvalidInput(format!(
                    "多会话模式必须传 target 参数指定目标数据库连接。可用目标：{}",
                    databases
                        .iter()
                        .map(|d| d.display_name.as_str())
                        .collect::<Vec<_>>()
                        .join("、")
                )));
            }
            let d = exec::multi_resolve_database(&databases, target)?;
            Ok(ResolvedTarget::Bound {
                resource_id: d.id.clone(),
                display: d.display_name.clone(),
            })
        }
        McpKind::Db => {
            if shared.bound_resource_id.lock().is_empty() {
                return Err(AppError::InvalidInput(format!(
                    "{} 未绑定资源",
                    shared.kind.label()
                )));
            }
            let resource_id = shared.bound_resource_id.lock().clone();
            let display = exec::profile_name_by_id(&shared.state, &resource_id);
            Ok(ResolvedTarget::Bound {
                resource_id,
                display,
            })
        }
        // File MCP 仅支持 bound 模式（绑定 file_account）；client 模式拒绝。
        McpKind::File if client_mode => Err(AppError::InvalidInput(format!(
            "{} 不支持客户端直连模式，请在页面绑定文件账号",
            shared.kind.label()
        ))),
        McpKind::File => {
            if shared.bound_resource_id.lock().is_empty() {
                return Err(AppError::InvalidInput(format!(
                    "{} 未绑定资源",
                    shared.kind.label()
                )));
            }
            let resource_id = shared.bound_resource_id.lock().clone();
            let display = exec::account_name_by_id(&shared.state, &resource_id);
            Ok(ResolvedTarget::Bound {
                resource_id,
                display,
            })
        }
    }
}
/// 读取 DB + multi 当前授权连接清单，并按 `read_only_resource_ids` 标注只读标记。
fn load_multi_databases(shared: &SharedState) -> AppResult<Vec<exec::MultiDatabase>> {
    let ids = shared.bound_resource_ids.lock().clone();
    let ro = shared.read_only_resource_ids.lock().clone();
    let (mut ds, _) = exec::multi_databases_lenient(&shared.state, &ids, false)?;
    for d in &mut ds {
        d.read_only = ro.contains(&d.id);
    }
    Ok(ds)
}

/// 纯函数：目标数据库标记为只读时，判定本次工具调用是否越权。返回 `Some(原因)` 即拦截。
///
/// - `source_sql`：始终拒绝（SQL 文件用于导入/变更，且无法保证无副作用）；
/// - `exec_sql`：按方言切分后逐条检查只读性（防 `SELECT 1; DROP TABLE t` 绕过）；
/// - `export_sql`：只读查询 + 写本地文件（引擎内部另做只读与单语句校验），放行。
fn check_db_readonly_violation(
    tool_name: &str,
    resource_name: &str,
    db_kind: &str,
    arguments: &Value,
) -> Option<String> {
    match tool_name {
        "source_sql" => Some(format!(
            "目标数据库连接「{resource_name}」已标记为只读，不允许执行 SQL 文件（source_sql）。\
             如需写入请先在 X-Term 的 MCP 页面取消该连接的只读保护"
        )),
        "exec_sql" => {
            let sql = arguments.get("sql").and_then(Value::as_str).unwrap_or("");
            crate::database::sqlfile::sql_readonly_violation(sql, db_kind).map(|reason| {
                format!(
                    "目标数据库连接「{resource_name}」已标记为只读，已拦截写入操作：{reason}"
                )
            })
        }
        _ => None,
    }
}

/// DB + multi 单连接只读守卫：目标连接在 `read_only_resource_ids` 内且操作越权时返回拒绝原因。
fn enforce_db_readonly(
    shared: &SharedState,
    tool_name: &str,
    target: &ResolvedTarget,
    arguments: &Value,
) -> Option<String> {
    if shared.kind != McpKind::Db || shared.resource_mode != "multi" {
        return None;
    }
    let ResolvedTarget::Bound {
        resource_id,
        display,
    } = target
    else {
        return None;
    };
    if !shared.read_only_resource_ids.lock().contains(resource_id) {
        return None;
    }
    let db_kind = exec::profile_kind_by_id(&shared.state, resource_id);
    check_db_readonly_violation(tool_name, display, &db_kind, arguments)
}

/// 按已解析的目标执行工具：按 kind 路由到对应的子分派函数。
///
/// - [`run_ssh_tool`]：exec_ssh / 文件三件套（bound/terminal/multi/client 四模式）
///   + 堡垒机模式的 7 个 bastion_* 工具；
/// - [`run_db_tool`]：exec_sql（bound / multi / client）；
/// - [`run_file_tool`]：文件三件套，绑定文件账号（S3 / FTP / FTPS / SMB / NFS，仅 bound）。
async fn run_target(
    shared: &Arc<SharedState>,
    tool_name: &str,
    target: &ResolvedTarget,
    arguments: &Value,
) -> AppResult<String> {
    match shared.kind {
        McpKind::Ssh => run_ssh_tool(shared, tool_name, target, arguments).await,
        McpKind::Db => run_db_tool(shared, tool_name, target, arguments).await,
        McpKind::File => run_file_tool(shared, tool_name, target, arguments).await,
    }
}

/// SSH kind 的工具执行分派。
///
/// 堡垒机模式下只处理 bastion_* 工具（目标统一为绑定的堡垒机会话配置，
/// 实际目标主机由参数 sessionId 在堡垒机会话表内路由）；其余模式处理
/// exec_ssh 与文件三件套（Bound=会话配置短连接 / Terminal=写入已打开终端
/// PTY / Direct=客户端直连）。
async fn run_ssh_tool(
    shared: &Arc<SharedState>,
    tool_name: &str,
    target: &ResolvedTarget,
    arguments: &Value,
) -> AppResult<String> {
    match tool_name {
        "exec_ssh" => {
            let command = exec::arg_command(arguments)?;
            // 单命令超时：工具参数 timeoutSeconds（默认 30s，上限 300s）。
            let timeout = exec::arg_timeout_seconds(arguments);
            match target {
                ResolvedTarget::Bound { resource_id, .. } => {
                    exec::exec_ssh_by_id(&shared.state, resource_id, &command, timeout).await
                }
                ResolvedTarget::Terminal { instance_id, .. } => {
                    // 终端标签页绑定：命令写入该终端 PTY 执行（支持跳板嵌套）。
                    exec::exec_ssh_terminal(&shared.state, instance_id, &command, timeout).await
                }
                ResolvedTarget::Direct {
                    host,
                    port,
                    username,
                    password,
                    ..
                } => {
                    exec::exec_ssh_direct(
                        host,
                        *port,
                        username,
                        password,
                        &command,
                        shared.state.clone(),
                        timeout,
                    )
                    .await
                }
            }
        }
        "list_files" => {
            let path = exec::arg_path(arguments)?;
            match target {
                ResolvedTarget::Bound { resource_id, .. } => {
                    exec::list_files_by_id(&shared.state, resource_id, &path).await
                }
                // 到终端所在的主机没有 SFTP 通道，列目录无从谈起（上传 / 下载另有
                // ZMODEM 通道，见下方两个分支）。
                ResolvedTarget::Terminal { .. } => Err(AppError::InvalidInput(
                    "终端标签页绑定模式不支持 list_files（没有到终端所在主机的 SFTP 通道）：\
                     请用 exec_ssh 执行 ls，或改绑 SSH 会话配置"
                        .into(),
                )),
                ResolvedTarget::Direct {
                    host,
                    port,
                    username,
                    password,
                    ..
                } => {
                    exec::list_files_direct(
                        host,
                        *port,
                        username,
                        password,
                        &path,
                        shared.state.clone(),
                    )
                    .await
                }
            }
        }
        "upload_file" => {
            let local_path = exec::arg_local_path(arguments)?;
            let remote_path = exec::arg_remote_path(arguments)?;
            match target {
                ResolvedTarget::Bound { resource_id, .. } => {
                    exec::upload_file_by_id(&shared.state, resource_id, &local_path, &remote_path)
                        .await
                }
                // 终端标签页绑定：没有到终端所在主机的 SFTP，改经 ZMODEM（rz）。
                ResolvedTarget::Terminal { instance_id, .. } => {
                    crate::mcp::zmodem::upload_file(
                        &shared.state,
                        instance_id,
                        &remote_path,
                        &local_path,
                    )
                    .await
                }
                ResolvedTarget::Direct {
                    host,
                    port,
                    username,
                    password,
                    ..
                } => {
                    exec::upload_file_direct(
                        host,
                        *port,
                        username,
                        password,
                        &local_path,
                        &remote_path,
                        shared.state.clone(),
                    )
                    .await
                }
            }
        }
        "download_file" => {
            let remote_path = exec::arg_remote_path(arguments)?;
            let local_path = exec::arg_local_path(arguments)?;
            match target {
                ResolvedTarget::Bound { resource_id, .. } => {
                    exec::download_file_by_id(&shared.state, resource_id, &remote_path, &local_path)
                        .await
                }
                // 终端标签页绑定：没有到终端所在主机的 SFTP，改经 ZMODEM（sz）。
                ResolvedTarget::Terminal { instance_id, .. } => {
                    crate::mcp::zmodem::download_file(
                        &shared.state,
                        instance_id,
                        &remote_path,
                        &local_path,
                    )
                    .await
                }
                ResolvedTarget::Direct {
                    host,
                    port,
                    username,
                    password,
                    ..
                } => {
                    exec::download_file_direct(
                        host,
                        *port,
                        username,
                        password,
                        &remote_path,
                        &local_path,
                        shared.state.clone(),
                    )
                    .await
                }
            }
        }
        // ---- 堡垒机模式（resolve_target 已限定目标为绑定的堡垒机会话配置） ----
        "bastion_list_hosts" => match target {
            ResolvedTarget::Bound { resource_id, .. } => {
                bastion::list_hosts(&shared.state, resource_id).await
            }
            _ => Err(AppError::InvalidInput(
                "bastion_list_hosts 仅在堡垒机模式下可用".into(),
            )),
        },
        "bastion_create_session" => {
            let host = exec::arg_host(arguments)?;
            match target {
                ResolvedTarget::Bound { resource_id, .. } => {
                    bastion::create_session(&shared.state, resource_id, &host).await
                }
                _ => Err(AppError::InvalidInput(
                    "bastion_create_session 仅在堡垒机模式下可用".into(),
                )),
            }
        }
        "bastion_session_exec" => {
            let session_id = bastion::arg_session_id(arguments)?;
            let command = exec::arg_command(arguments)?;
            let timeout = exec::arg_timeout_seconds(arguments);
            match target {
                ResolvedTarget::Bound { .. } => {
                    bastion::session_exec(&session_id, &command, &shared.state, timeout).await
                }
                _ => Err(AppError::InvalidInput(
                    "bastion_session_exec 仅在堡垒机模式下可用".into(),
                )),
            }
        }
        "bastion_close_session" => {
            let session_id = bastion::arg_session_id(arguments)?;
            match target {
                ResolvedTarget::Bound { .. } => bastion::close_session(&session_id).await,
                _ => Err(AppError::InvalidInput(
                    "bastion_close_session 仅在堡垒机模式下可用".into(),
                )),
            }
        }
        "bastion_upload_file" => {
            let session_id = bastion::arg_session_id(arguments)?;
            let local_path = exec::arg_local_path(arguments)?;
            let remote_path = exec::arg_remote_path(arguments)?;
            match target {
                ResolvedTarget::Bound { .. } => {
                    bastion::upload_file(&session_id, &local_path, &remote_path, &shared.state)
                        .await
                }
                _ => Err(AppError::InvalidInput(
                    "bastion_upload_file 仅在堡垒机模式下可用".into(),
                )),
            }
        }
        "bastion_download_file" => {
            let session_id = bastion::arg_session_id(arguments)?;
            let remote_path = exec::arg_remote_path(arguments)?;
            let local_path = exec::arg_local_path(arguments)?;
            match target {
                ResolvedTarget::Bound { .. } => {
                    bastion::download_file(&session_id, &remote_path, &local_path, &shared.state)
                        .await
                }
                _ => Err(AppError::InvalidInput(
                    "bastion_download_file 仅在堡垒机模式下可用".into(),
                )),
            }
        }
        other => Err(AppError::InvalidInput(format!(
            "{} 不提供工具 `{}`",
            shared.kind.label(),
            other
        ))),
    }
}

/// DB kind 的工具执行分派（exec_sql / export_sql / source_sql；Bound=绑定 profile 或
/// 多会话模式按 target 路由到的连接 / Direct=客户端直连）。
async fn run_db_tool(
    shared: &Arc<SharedState>,
    tool_name: &str,
    target: &ResolvedTarget,
    arguments: &Value,
) -> AppResult<String> {
    match tool_name {
        "exec_sql" => {
            let sql = exec::arg_sql(arguments)?;
            let limit = exec::arg_limit(arguments);
            match target {
                ResolvedTarget::Bound { resource_id, .. } => {
                    // 默认库见 db_default_database。
                    let database = db_default_database(shared, arguments);
                    exec::exec_sql_by_id(
                        &shared.state,
                        resource_id,
                        &sql,
                        limit,
                        database.as_deref(),
                    )
                    .await
                }
                // DB MCP 不会产生 Terminal 目标（resolve_target 已限定），防御性分支。
                ResolvedTarget::Terminal { .. } => Err(AppError::InvalidInput(
                    "数据库 MCP 不支持终端标签页绑定".into(),
                )),
                ResolvedTarget::Direct {
                    host,
                    port,
                    username,
                    password,
                    ..
                } => {
                    // 客户端直连：database / dbKind 取参数（可选），未传则不指定
                    // 默认库 / 按 mysql 处理。
                    let database = exec::arg_database(arguments);
                    let db_kind = exec::arg_db_kind(arguments);
                    exec::exec_sql_direct(
                        &db_kind,
                        host,
                        *port,
                        username,
                        password,
                        database.as_deref(),
                        &sql,
                        limit,
                    )
                    .await
                }
            }
        }
        // SQL 文件导出 / 执行：与文件传输工具一样默认强制确认（full 完全访问
        // 模式除外，见 handle_tool_call 的 is_local_file_tool），这里只管执行。
        "export_sql" => {
            let local_path = exec::arg_local_path(arguments)?;
            let spec = exec::arg_export_spec(arguments);
            let all_tables = exec::arg_all_tables(arguments);
            let source = db_source(shared, target, arguments)?;
            exec::export_sql(&shared.state, &source, &spec, all_tables, &local_path).await
        }
        "source_sql" => {
            let local_path = exec::arg_local_path(arguments)?;
            let limit = exec::arg_source_timeout(arguments);
            let source = db_source(shared, target, arguments)?;
            exec::source_sql(&shared.state, &source, &local_path, limit).await
        }
        other => Err(AppError::InvalidInput(format!(
            "{} 不提供工具 `{}`",
            shared.kind.label(),
            other
        ))),
    }
}

/// DB 工具的默认库：client / multi 模式取工具参数 `database`（可选，覆盖连接的
/// 默认库）；绑定模式用页面绑定的具体库（bound_database）。
fn db_default_database(shared: &SharedState, arguments: &Value) -> Option<String> {
    if shared.resource_mode == "client" || shared.resource_mode == "multi" {
        exec::arg_database(arguments)
    } else {
        shared.bound_database.clone()
    }
}

/// export_sql / source_sql 的数据库来源：Bound（绑定的 / 多会话按 target 路由到的
/// profile）或 Direct（客户端直连参数）；标签沿用确认卡片上的展示名，写进导出
/// 文件头的「来源」。
fn db_source(
    shared: &SharedState,
    target: &ResolvedTarget,
    arguments: &Value,
) -> AppResult<exec::DbSource> {
    let database = db_default_database(shared, arguments);
    match target {
        ResolvedTarget::Bound {
            resource_id,
            display,
        } => Ok(exec::DbSource {
            label: display.clone(),
            database,
            how: exec::DbHow::Profile {
                profile_id: resource_id.clone(),
            },
        }),
        ResolvedTarget::Direct {
            host,
            port,
            username,
            password,
            display,
        } => Ok(exec::DbSource {
            label: display.clone(),
            database,
            how: exec::DbHow::Direct {
                kind: exec::arg_db_kind(arguments),
                host: host.clone(),
                port: *port,
                username: username.clone(),
                password: password.clone(),
            },
        }),
        // DB MCP 不会产生 Terminal 目标（resolve_target 已限定），防御性分支。
        ResolvedTarget::Terminal { .. } => Err(AppError::InvalidInput(
            "数据库 MCP 不支持终端标签页绑定".into(),
        )),
    }
}

/// File kind 的工具执行分派（绑定文件账号，仅 bound 模式）。
async fn run_file_tool(
    shared: &Arc<SharedState>,
    tool_name: &str,
    target: &ResolvedTarget,
    arguments: &Value,
) -> AppResult<String> {
    // resolve_target 已拒绝 File 的 client/terminal 模式，这里防御性统一拦截。
    let ResolvedTarget::Bound { resource_id, .. } = target else {
        return Err(AppError::InvalidInput(format!(
            "{} 不支持终端绑定/客户端直连模式",
            shared.kind.label()
        )));
    };
    match tool_name {
        "list_files" => {
            // 根目录按工具描述传空串（S3 bucket 根 / SMB 共享根 / NFS 导出根）：
            // 不能用 arg_path，它把空串当成缺少参数。
            let path = exec::arg_path_allow_empty(arguments)?;
            exec::list_files_by_account(&shared.state, resource_id, &path).await
        }
        "upload_file" => {
            let local_path = exec::arg_local_path(arguments)?;
            let remote_path = exec::arg_remote_path(arguments)?;
            exec::upload_file_by_account(&shared.state, resource_id, &local_path, &remote_path)
                .await
        }
        "download_file" => {
            let remote_path = exec::arg_remote_path(arguments)?;
            let local_path = exec::arg_local_path(arguments)?;
            exec::download_file_by_account(&shared.state, resource_id, &remote_path, &local_path)
                .await
        }
        other => Err(AppError::InvalidInput(format!(
            "{} 不提供工具 `{}`",
            shared.kind.label(),
            other
        ))),
    }
}


/// 构造发给前端的确认请求参数副本。
///
/// client 模式下工具参数含 password，原样透传会把明文密码送进前端浮层/事件，
/// 这里剔除后返回（执行仍用原始 arguments）。
fn redact_arguments(shared: &SharedState, arguments: &Value) -> Value {
    if shared.resource_mode != "client" {
        return arguments.clone();
    }
    let mut map = arguments.as_object().cloned().unwrap_or_default();
    map.remove("password");
    Value::Object(map)
}

/// 把一个 `AppResult<String>`（工具输出）封装成 MCP `tools/call` 的 result JSON。
///
/// 错误也以 `{content, isError:true}` 形式返回（MCP 规范允许在 isError 里标记）。
fn tool_text_result(res: AppResult<String>) -> Value {
    match res {
        Ok(text) => json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false,
        }),
        Err(e) => json!({
            "content": [{ "type": "text", "text": e.to_string() }],
            "isError": true,
        }),
    }
}

/// 追加一行执行日志到日志文件（若开启）。
fn append_log(log_path: &Option<PathBuf>, line: &str) {
    if let Some(path) = log_path {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(path) {
            let _ = writeln!(f, "{}", line);
        }
    }
}

/// MCP 实例类型的短标识（审计来源用：`mcp:ssh` / `mcp:db` / `mcp:file`）。
fn kind_key(kind: &McpKind) -> &'static str {
    match kind {
        McpKind::Ssh => "ssh",
        McpKind::Db => "db",
        McpKind::File => "file",
    }
}

/// 记录一次工具执行到日志，并写入审计。
///
/// 执行日志文件可以关（`enableLog`），审计不受影响、只受设置里的分类开关控制。
/// `approval`：`manual`（人工确认后执行）| `auto`（自动 / 白名单 / 完全访问放行 / 只读工具）。
/// `arguments` 会经 [`redact_arguments`] 去掉密码后再进审计。
#[allow(clippy::too_many_arguments)]
fn log_execution(
    shared: &SharedState,
    client: &str,
    tool_name: &str,
    approval: &'static str,
    target: &str,
    description: &str,
    arguments: &Value,
    res: &AppResult<String>,
    elapsed_ms: u64,
) {
    let status = match res {
        Ok(_) => "OK".to_string(),
        Err(e) => format!("ERR: {e}"),
    };
    let line = format!(
        "[{}] {} | {} | {} ({}ms)",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        tool_name,
        description,
        status,
        elapsed_ms,
    );
    append_log(&shared.log_path, &line);
    crate::audit::record(
        &shared.state,
        crate::audit::Event {
            category: crate::audit::category::MCP,
            source: format!("mcp:{}", kind_key(&shared.kind)),
            action: tool_name.into(),
            target: target.into(),
            summary: format!("{description}｜{status}"),
            detail: serde_json::json!({
                "client": client,
                "arguments": redact_arguments(shared, arguments),
                "status": status,
                "output": res.as_ref().ok(),
            }),
            result: if res.is_ok() { "ok" } else { "error" },
            approval: Some(approval),
            duration_ms: Some(elapsed_ms),
        },
    );
}

/// 审计：没有执行就结束的调用（用户拒绝 / 审批请求没能发出）。
#[allow(clippy::too_many_arguments)]
fn audit_mcp_not_executed(
    shared: &SharedState,
    client: &str,
    tool_name: &str,
    target: &str,
    description: &str,
    arguments: &Value,
    approval: &'static str,
) {
    crate::audit::record(
        &shared.state,
        crate::audit::Event {
            category: crate::audit::category::MCP,
            source: format!("mcp:{}", kind_key(&shared.kind)),
            action: tool_name.into(),
            target: target.into(),
            summary: description.into(),
            detail: serde_json::json!({
                "client": client,
                "arguments": redact_arguments(shared, arguments),
            }),
            result: "rejected",
            approval: Some(approval),
            duration_ms: None,
        },
    );
}

/// 只读工具执行前预先解析目标展示名（用于日志，失败时回退占位）。
fn resolve_target_display(shared: &SharedState, arguments: &Value) -> String {
    resolve_target(shared, arguments)
        .map(|t| t.display_name())
        .unwrap_or_else(|_| "(未知目标)".into())
}

// ===========================================================================
// JSON-RPC 类型
// ===========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    /// JSON-RPC 请求 id。通知（notification）无此字段，serde default 为 Null。
    #[serde(default)]
    pub id: Value,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
}

impl JsonRpcResponse {
    pub fn success(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: Value, code: i64, message: &str) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

// ===========================================================================
// SharedState 便捷访问
// ===========================================================================

impl SharedState {
    /// 获取 approval registry（从 AppState 取）。
    fn approval_registry(&self) -> SharedApprovalRegistry {
        self.state.approval_registry.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::FromRequest;
    use axum::http::Request;

    /// 回归：SSE endpoint 事件下发的查询参数名是 camelCase 的 `sessionId`
    /// （客户端按原样回传），MessagesQuery 必须同时接受两种拼写——此前只有
    /// snake_case 字段名，握手后所有 POST 都因取不到会话 id 被 400 拒绝。
    #[tokio::test]
    async fn messages_query_accepts_camel_case_session_id() {
        let req = Request::builder()
            .uri("/messages?sessionId=abc123")
            .body(Body::empty())
            .unwrap();
        let q = Query::<MessagesQuery>::from_request(req, &()).await.unwrap();
        assert_eq!(q.session_id.as_deref(), Some("abc123"));

        let req = Request::builder()
            .uri("/messages?session_id=xyz")
            .body(Body::empty())
            .unwrap();
        let q = Query::<MessagesQuery>::from_request(req, &()).await.unwrap();
        assert_eq!(q.session_id.as_deref(), Some("xyz"));
    }

    /// #30：没有 id（或 id 为 null）的消息是通知，JSON-RPC 规定不得回应——包括
    /// 未知方法的通知。此前 SSE 路径会给它回一条 id 为 null 的 -32601 错误。
    #[test]
    fn message_without_id_is_a_notification() {
        let parse = |s: &str| serde_json::from_str::<JsonRpcRequest>(s).unwrap();
        assert!(is_notification(&parse(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
        )));
        assert!(is_notification(&parse(
            r#"{"jsonrpc":"2.0","id":null,"method":"notifications/cancelled"}"#
        )));
        assert!(is_notification(&parse(
            r#"{"jsonrpc":"2.0","method":"some/unknown/notification"}"#
        )));

        for id in [r#""abc""#, "7"] {
            assert!(!is_notification(&parse(&format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"ping"}}"#
            ))));
        }
    }

    /// 纯通知的应答：202、无响应体；给了会话 id 才带 `mcp-session-id` 头。
    #[test]
    fn accepted_no_body_has_status_202_and_optional_session_header() {
        let resp = accepted_no_body(None);
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert!(!resp.headers().contains_key(MCP_SESSION_ID));

        let resp = accepted_no_body(Some("sid-1"));
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert_eq!(resp.headers().get(MCP_SESSION_ID).unwrap(), "sid-1");
    }

    /// 合成的「当前时刻」与一张会话表，`idle_secs[i]` 是会话 `s{i}` 的空闲秒数。
    ///
    /// 时刻往后推 60 小时再减：`Instant` 在 Windows 上从开机起算，直接用 `now()` 减
    /// 一两天会在刚开机的机器上下溢。
    fn clock(idle_secs: &[u64]) -> (std::time::Instant, HashMap<String, std::time::Instant>) {
        let now = std::time::Instant::now() + std::time::Duration::from_secs(60 * 3600);
        let sessions = idle_secs
            .iter()
            .enumerate()
            .map(|(i, secs)| (format!("s{i}"), now - std::time::Duration::from_secs(*secs)))
            .collect();
        (now, sessions)
    }

    /// 剩余会话的 id（排序后比较，HashMap 的迭代顺序不确定）。
    fn sorted(mut ids: Vec<String>) -> Vec<String> {
        ids.sort();
        ids
    }

    /// #31：空闲超过保留时长的会话被清掉（最空闲的先清，结果可复现），其余保留。
    #[test]
    fn prune_drops_only_idle_sessions() {
        let (now, mut sessions) = clock(&[0, 60, 3600, 24 * 3600 + 1, 48 * 3600]);

        let removed = prune_streamable_sessions(
            &mut sessions,
            now,
            STREAMABLE_SESSION_TTL,
            STREAMABLE_SESSION_MAX,
        );

        assert_eq!(removed, ["s4", "s3"]);
        assert_eq!(sorted(sessions.keys().cloned().collect()), ["s0", "s1", "s2"]);
    }

    /// #31：超过上限时只淘汰最久未活动的几个，不再整张清空。
    #[test]
    fn prune_evicts_oldest_when_over_limit() {
        let (now, mut sessions) = clock(&[900, 100, 700, 300, 500]);

        let removed = prune_streamable_sessions(&mut sessions, now, STREAMABLE_SESSION_TTL, 3);

        assert_eq!(removed, ["s0", "s2"]);
        assert_eq!(sorted(sessions.keys().cloned().collect()), ["s1", "s3", "s4"]);
    }

    /// #31：都没超限时什么都不动。
    #[test]
    fn prune_is_a_noop_under_limit_and_within_ttl() {
        let (now, mut sessions) = clock(&[1, 2, 3]);
        assert!(prune_streamable_sessions(&mut sessions, now, STREAMABLE_SESSION_TTL, 3).is_empty());
        assert_eq!(sessions.len(), 3);
    }

    /// DB MCP 支持多会话模式（multi）。此前 multi 仅 SSH 支持：DB 配成 multi 会被
    /// 回退成单资源绑定（而启动校验又要求绑定单个连接）。
    #[test]
    fn db_kind_supports_multi_mode() {
        assert_eq!(resolve_resource_mode(McpKind::Db, "multi"), "multi");
        assert_eq!(resolve_resource_mode(McpKind::Ssh, "multi"), "multi");
        // File 不支持多机 / 堡垒机；堡垒机仅 SSH。
        assert_eq!(resolve_resource_mode(McpKind::File, "multi"), "bound");
        assert_eq!(resolve_resource_mode(McpKind::Db, "bastion"), "bound");
        assert_eq!(resolve_resource_mode(McpKind::Ssh, "bastion"), "bastion");
        // 直连各 kind 通用；未知值按绑定模式。
        assert_eq!(resolve_resource_mode(McpKind::Db, "client"), "client");
        assert_eq!(resolve_resource_mode(McpKind::Db, "nonsense"), "bound");
        assert_eq!(resolve_resource_mode(McpKind::Db, "bound"), "bound");
    }

    /// 多会话单连接只读守卫：放行只读 exec_sql 与 export_sql，硬拦截写语句、
    /// 多语句夹带写操作与 source_sql。
    #[test]
    fn multi_db_readonly_guard_blocks_writes_and_source_sql() {
        let sel = json!({ "sql": "SELECT id, name FROM users LIMIT 10" });
        assert!(check_db_readonly_violation("exec_sql", "生产库", "mysql", &sel).is_none());
        let exp = json!({ "table": "users", "localPath": "/tmp/u.sql" });
        assert!(check_db_readonly_violation("export_sql", "生产库", "mysql", &exp).is_none());

        // 写 SQL（单语句与多语句拼接）均拦截
        let upd = json!({ "sql": "UPDATE users SET active = 0 WHERE id = 1" });
        let err = check_db_readonly_violation("exec_sql", "生产库", "mysql", &upd).unwrap();
        assert!(err.contains("生产库") && err.contains("只读"), "{err}");

        let multi = json!({ "sql": "SELECT 1; DROP TABLE users;" });
        assert!(
            check_db_readonly_violation("exec_sql", "生产库", "postgres", &multi).is_some(),
            "多语句里夹带 DROP 必须拦截"
        );

        // source_sql 一律拦截
        let src = json!({ "localPath": "/tmp/init.sql" });
        let err = check_db_readonly_violation("source_sql", "生产库", "mysql", &src).unwrap();
        assert!(err.contains("source_sql") && err.contains("只读"), "{err}");
    }
}
