//! 多窗口：终端标签拖出为独立窗口，以及多窗口下的全局协调。
//!
//! # 标签拖拽的分工
//!
//! 窗口内的标签拖拽由网页侧用 Pointer Events 驱动（前端 TabBar.vue）。指针离开
//! 窗口后 WebView2 是否继续派发 pointermove/pointerup 取决于鼠标捕获是否保持，
//! 并不可靠；而"落点在哪个窗口的哪个位置""何时松手"必须是确定的。所以拖拽
//! 一开始（[`tab_drag_begin`]），本模块起一个轮询线程直接读取系统鼠标位置与
//! 左键状态，按各窗口客户区矩形判定落点：
//! - 指针在**另一个窗口**上 → 向该窗口发 [`EVENT_DRAG_TARGET`]，由它画插入线/分屏预览；
//! - 指针离开源窗口 → 显示跟随指针的预览图像（网页画不到窗口外）；
//! - 左键松开 → 向源窗口发 [`EVENT_DRAG_RELEASE`]，源窗口据此把页签交给
//!   [`tab_detach`]（新建窗口）或 [`tab_transfer`]（并入目标窗口）。
//!
//! 网页侧自己收到 pointerup 且位置在窗口外时也会调用 [`tab_drag_release`]，
//! 与轮询共用同一例程且只执行一次——无论哪一侧先发现松手，结果一致。
//!
//! # 交接不丢连接
//!
//! 终端连接与输出缓冲都在后端（[`crate::state::AppState::terminals`]），窗口只是
//! 渲染端。页签跨窗口移动时连接原样保留：源窗口把页签状态序列化成快照交给本
//! 模块中转，目标窗口的网页用快照里的实例 id 重新 attach（回放输出缓冲）。
//! 快照对本模块是不透明 JSON，结构由前端 `TabSnapshot` 定义。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, State, WebviewWindow};

use crate::error::{AppError, AppResult};
use crate::state::AppState;

/// 主窗口 label（tauri.conf.json 里配置的启动窗口）。
pub const MAIN_LABEL: &str = "main";
/// 拖出标签新建的窗口 label 前缀；capabilities 按 `term-*` 授权。
pub const TERM_WINDOW_PREFIX: &str = "term-";

/// 松手判定结果：发给拖拽的**源窗口**。
pub const EVENT_DRAG_RELEASE: &str = "tab-drag:release";
/// 拖拽会话被后端终止而没有判定落点（会话过期 / 兜底超时）：源窗口取消拖拽。
pub const EVENT_DRAG_CANCEL: &str = "tab-drag:cancel";
/// 拖拽经过本窗口：发给指针所在的**目标窗口**（active=false 时清掉高亮）。
pub const EVENT_DRAG_TARGET: &str = "tab-drag:target";
/// 其它窗口把页签拖到了本窗口：发给目标窗口，payload 见 [`TabAdoptEvent`]。
pub const EVENT_TAB_ADOPT: &str = "tab:adopt";
/// 设置已保存：各窗口重新加载（每个窗口的 settings store 是独立副本）。
pub const EVENT_SETTINGS_CHANGED: &str = "app:settings-changed";
/// 会话/分组配置有变更：各窗口重新加载会话树。
pub const EVENT_SESSIONS_CHANGED: &str = "app:sessions-changed";
/// 保险库被某个窗口锁定 / 解锁：其它窗口同步。
pub const EVENT_VAULT_LOCKED: &str = "app:vault-locked";
pub const EVENT_VAULT_UNLOCKED: &str = "app:vault-unlocked";
/// 即将退出整个应用：各窗口冲刷未落盘的状态。
pub const EVENT_EXIT_FLUSH: &str = "app:exit-flush";

/// 新窗口的最小逻辑尺寸（与主窗口配置的 minWidth/minHeight 一致）。
const TERM_WINDOW_MIN_W: f64 = 900.0;
const TERM_WINDOW_MIN_H: f64 = 600.0;
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// 开始跟踪后这么久还没观察到左键按下：会话已过期（拖拽必然按着左键进行）。
const DRAG_ARM_TIMEOUT: Duration = Duration::from_millis(600);
/// 兜底：拖拽会话的最长生命周期（正常由松手或 `tab_drag_end` 结束）。
const DRAG_MAX_LIFETIME: Duration = Duration::from_secs(600);
/// 目标窗口确认接管页签的等待上限。
const TRANSFER_ACK_TIMEOUT: Duration = Duration::from_millis(1500);
/// 退出前给各窗口冲刷未落盘状态的时间。
const EXIT_FLUSH_WAIT: Duration = Duration::from_millis(400);

/// 拖出窗口后跟随指针的预览图像：网页侧用 canvas 渲染，原始 RGBA，物理像素。
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DragImage {
    pub width: i32,
    pub height: i32,
    /// base64 编码的 RGBA 字节（width × height × 4）。
    pub rgba: String,
    /// 热点：指针相对图像左上角的偏移（物理像素）。
    pub hot_x: i32,
    pub hot_y: i32,
}

/// [`EVENT_DRAG_TARGET`] 的 payload。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DragTargetEvent {
    /// false = 指针已离开本窗口，清掉落点高亮。
    pub active: bool,
    /// 指针相对本窗口客户区的逻辑坐标。
    pub x: f64,
    pub y: f64,
    /// 发起拖拽的窗口 label。
    pub source: String,
}

/// [`EVENT_DRAG_RELEASE`] 的 payload。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DragReleaseEvent {
    /// `"window"` = 落在另一个窗口上；`"outside"` = 不在任何窗口的客户区内；
    /// `"source"` = 实际落在源窗口内（只在网页侧丢失松手事件时出现）。
    pub kind: String,
    /// 目标窗口 label（kind = window 时有值）。
    pub label: Option<String>,
    /// 指针相对目标窗口客户区的逻辑坐标（kind = window 时有值）。
    pub x: Option<f64>,
    pub y: Option<f64>,
    /// 指针的屏幕物理坐标（新建窗口时按它定位）。
    pub screen_x: f64,
    pub screen_y: f64,
}

/// [`EVENT_TAB_ADOPT`] 的 payload。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TabAdoptEvent {
    /// 目标窗口接管后回 `tab_adopted` 用它确认。
    pub transfer_id: String,
    pub tabs: Vec<serde_json::Value>,
    /// 指针相对目标窗口客户区的逻辑坐标。
    pub x: f64,
    pub y: f64,
    /// 来源窗口 label。
    pub source: String,
}

/// [`EVENT_SESSIONS_CHANGED`] 的 payload。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionsChangedEvent {
    /// 被删除的会话配置 id：其它窗口据此关掉属于它的终端页签。
    pub deleted_session_id: Option<String>,
}

/// 新窗口里哪个点对齐指针（相对新窗口客户区左上角的逻辑坐标）。
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Anchor {
    pub x: f64,
    pub y: f64,
}

/// 整个应用（所有窗口）仍在运行的会话数，退出确认用。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveSessions {
    pub terminals: usize,
    pub monitors: usize,
    pub db: usize,
}

/// 一次拖拽期间不变的窗口客户区快照（物理像素）。
struct WinRect {
    label: String,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f64,
}

/// 命中的窗口：label + 指针相对其客户区的逻辑坐标。
type Hit = (String, f64, f64);

struct DragSession {
    source: String,
    /// 拖拽时窗口不会被移动，取一次快照即可（省去每轮向主线程查询）。
    rects: Vec<WinRect>,
    shared: Mutex<DragShared>,
    /// 是否按系统左键状态判定松手（鼠标拖拽）。触屏拖拽不改变左键状态，
    /// 只能由网页侧的 `tab_drag_release` 报告松手。
    track_button: bool,
}

#[derive(Default)]
struct DragShared {
    /// 松手例程已执行（只执行一次）。
    released: bool,
    /// 会话结束：轮询线程下一轮退出并清理。
    finished: bool,
}

struct Inner {
    /// 焦点顺序：最近获得焦点的窗口在前。
    focus_order: Mutex<Vec<String>>,
    /// 待接管的页签快照：目标窗口 label -> 快照列表。
    handoff: Mutex<HashMap<String, Vec<serde_json::Value>>>,
    /// 当前拖拽会话（同一时刻只有一次拖拽：只有一只鼠标）。
    drag: Mutex<Option<Arc<DragSession>>>,
    /// 等待目标窗口确认的转移：transferId -> 通知发送端。
    transfers: Mutex<HashMap<String, tokio::sync::oneshot::Sender<()>>>,
    next_id: AtomicU64,
}

/// 多窗口全局状态（`app.manage` 注入，命令用 `State<'_, MultiWindow>` 取）。
pub struct MultiWindow {
    inner: Arc<Inner>,
}

impl Default for MultiWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl MultiWindow {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                focus_order: Mutex::new(Vec::new()),
                handoff: Mutex::new(HashMap::new()),
                drag: Mutex::new(None),
                transfers: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(0),
            }),
        }
    }

    fn next_id(&self, prefix: &str) -> String {
        let n = self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{prefix}{n}")
    }

    /// 最近获得焦点且仍然存在的窗口：认证挑战等"该弹给谁"的路由，
    /// 以及拖拽命中时重叠窗口的层叠顺序。
    pub fn focused_window(&self, app: &AppHandle) -> Option<String> {
        let mut order = self.inner.focus_order.lock();
        // 顺手清掉已销毁的窗口。
        order.retain(|label| app.get_webview_window(label).is_some());
        order.first().cloned()
    }

    fn on_focused(&self, label: &str) {
        let mut order = self.inner.focus_order.lock();
        order.retain(|l| l != label);
        order.insert(0, label.to_string());
    }

    /// 窗口已销毁：忘掉它的焦点记录、未接管的快照，并终止它发起的拖拽。
    fn forget_window(&self, label: &str) {
        self.inner.focus_order.lock().retain(|l| l != label);
        self.inner.handoff.lock().remove(label);
        self.end_drag(label);
    }

    fn set_handoff(&self, label: &str, tabs: Vec<serde_json::Value>) {
        self.inner.handoff.lock().insert(label.to_string(), tabs);
    }

    fn take_handoff(&self, label: &str) -> Vec<serde_json::Value> {
        self.inner.handoff.lock().remove(label).unwrap_or_default()
    }

    /// 开始跟踪一次拖拽（拖拽真正进入激活状态后由源窗口的网页调用）。
    fn begin_drag(
        &self,
        app: &AppHandle,
        source: &str,
        image: Option<DragImage>,
        track_button: bool,
    ) {
        let focused = self.inner.focus_order.lock().clone();
        let rects = snapshot_windows(app, &focused);
        let session = Arc::new(DragSession {
            source: source.to_string(),
            rects,
            shared: Mutex::new(DragShared::default()),
            track_button,
        });
        // 上一轮还没结束（异常残留）：让它结束，新一轮接管。
        if let Some(old) = self.inner.drag.lock().replace(Arc::clone(&session)) {
            old.shared.lock().finished = true;
        }
        let image_slot: ImageSlot = Arc::new(Mutex::new(None));
        if let Some(image) = image {
            image_create(app, Arc::clone(&image_slot), image);
        }
        let inner = Arc::clone(&self.inner);
        let poll_app = app.clone();
        let poll_slot = Arc::clone(&image_slot);
        let spawned = std::thread::Builder::new()
            .name("xterm-tab-drag".into())
            .spawn(move || drag_loop(poll_app, inner, session, poll_slot));
        if spawned.is_err() {
            // 跟踪线程起不来：撤销会话，网页侧退回"窗口外松手 = 取消"。
            self.end_drag(source);
            image_destroy(app, image_slot);
        }
    }

    /// 源窗口的网页已自行收尾（窗口内排序/分屏完成、Esc 取消）。
    fn end_drag(&self, source: &str) {
        let mut current = self.inner.drag.lock();
        if current.as_ref().is_some_and(|s| s.source == source) {
            if let Some(session) = current.take() {
                session.shared.lock().finished = true;
            }
        }
    }

    /// 源窗口的网页在窗口外收到了松手：立即执行松手判定（与轮询共用例程）。
    fn release_drag(&self, app: &AppHandle, source: &str) {
        let current = self.inner.drag.lock().clone();
        if let Some(session) = current {
            if session.source == source {
                do_release(app, &self.inner, &session);
            }
        }
    }
}

/// 应用级钩子：窗口获得焦点 / 销毁时同步多窗口状态（lib.rs 的 on_window_event）。
pub fn on_window_event(window: &tauri::Window, event: &tauri::WindowEvent) {
    let app = window.app_handle();
    let Some(multi) = app.try_state::<MultiWindow>() else {
        return;
    };
    match event {
        tauri::WindowEvent::Focused(true) => multi.on_focused(window.label()),
        tauri::WindowEvent::Destroyed => multi.forget_window(window.label()),
        _ => {}
    }
}

/// 向所有窗口广播"会话配置已变更"（CRUD 命令成功后调用）。
pub fn notify_sessions_changed(app: &AppHandle, deleted_session_id: Option<String>) {
    let payload = SessionsChangedEvent { deleted_session_id };
    if let Err(e) = app.emit(EVENT_SESSIONS_CHANGED, payload) {
        log::warn!("广播会话配置变更失败: {e}");
    }
}

// ---------------------------------------------------------------------------
// 拖拽跟踪
// ---------------------------------------------------------------------------

fn client_rect(app: &AppHandle, label: String) -> Option<WinRect> {
    let win = app.get_webview_window(&label)?;
    // 隐藏到托盘 / 最小化的窗口不是合法落点。
    if !win.is_visible().unwrap_or(false) || win.is_minimized().unwrap_or(false) {
        return None;
    }
    let pos = win.inner_position().ok()?;
    let size = win.inner_size().ok()?;
    Some(WinRect {
        label,
        x: pos.x,
        y: pos.y,
        w: size.width as i32,
        h: size.height as i32,
        scale: win.scale_factor().unwrap_or(1.0),
    })
}

/// 所有可见窗口的客户区快照：焦点顺序靠前的排在前面（指针落在重叠区域时，
/// 用户看到的正是更靠上的那个窗口）。
fn snapshot_windows(app: &AppHandle, focused: &[String]) -> Vec<WinRect> {
    let mut order: Vec<String> = focused.to_vec();
    let mut rest: Vec<String> = app
        .webview_windows()
        .into_keys()
        .filter(|label| !order.contains(label))
        .collect();
    // HashMap 顺序随机：固定一个确定的顺序。
    rest.sort();
    order.extend(rest);
    order
        .into_iter()
        .filter_map(|label| client_rect(app, label))
        .collect()
}

/// 指针落在哪个窗口的客户区内；返回 (label, 相对客户区的逻辑坐标)。
fn hit_in(rects: &[WinRect], x: f64, y: f64) -> Option<Hit> {
    rects
        .iter()
        .find(|r| {
            x >= r.x as f64
                && y >= r.y as f64
                && x < (r.x + r.w) as f64
                && y < (r.y + r.h) as f64
        })
        .map(|r| {
            (
                r.label.clone(),
                (x - r.x as f64) / r.scale,
                (y - r.y as f64) / r.scale,
            )
        })
}

fn locate(app: &AppHandle, rects: &[WinRect]) -> Option<(PhysicalPosition<f64>, Option<Hit>)> {
    let cursor = app.cursor_position().ok()?;
    let hit = hit_in(rects, cursor.x, cursor.y);
    Some((cursor, hit))
}

fn release_event(source: &str, cursor: PhysicalPosition<f64>, hit: Option<Hit>) -> DragReleaseEvent {
    let (kind, label, x, y) = match hit {
        Some((label, x, y)) if label != source => ("window", Some(label), Some(x), Some(y)),
        Some(_) => ("source", None, None, None),
        None => ("outside", None, None, None),
    };
    DragReleaseEvent {
        kind: kind.into(),
        label,
        x,
        y,
        screen_x: cursor.x,
        screen_y: cursor.y,
    }
}

/// 松手例程（只执行一次）：按指针位置判定落点并通知源窗口，随后结束会话。
fn do_release(app: &AppHandle, inner: &Inner, session: &Arc<DragSession>) {
    {
        let mut shared = session.shared.lock();
        if shared.released {
            return;
        }
        shared.released = true;
        shared.finished = true;
    }
    // 从注册表摘除：之后源窗口迟到的 tab_drag_end / tab_drag_release 都是空操作。
    {
        let mut current = inner.drag.lock();
        if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, session)) {
            *current = None;
        }
    }
    let event = match locate(app, &session.rects) {
        Some((cursor, hit)) => release_event(&session.source, cursor, hit),
        None => release_event(&session.source, PhysicalPosition::new(0.0, 0.0), None),
    };
    if let Err(e) = app.emit_to(session.source.as_str(), EVENT_DRAG_RELEASE, event) {
        log::warn!("[tab-drag] 通知源窗口 {} 松手失败: {e}", session.source);
    }
}

fn drag_loop(
    app: AppHandle,
    inner: Arc<Inner>,
    session: Arc<DragSession>,
    image: ImageSlot,
) {
    let started = Instant::now();
    let mut armed = !session.track_button;
    let mut last_target: Option<String> = None;
    let mut image_visible = false;
    let mut last_cursor: Option<(f64, f64)> = None;
    // 会话被这里终止而网页侧并不知情（过期 / 兜底超时）时通知它取消拖拽，
    // 免得源窗口的浮层一直卡着。
    let cancel = |app: &AppHandle| {
        if let Err(e) = app.emit_to(session.source.as_str(), EVENT_DRAG_CANCEL, ()) {
            log::warn!("[tab-drag] 通知源窗口 {} 取消拖拽失败: {e}", session.source);
        }
    };

    loop {
        std::thread::sleep(POLL_INTERVAL);
        if session.shared.lock().finished {
            break;
        }
        if started.elapsed() > DRAG_MAX_LIFETIME {
            cancel(&app);
            break;
        }
        // 鼠标拖拽必然按着左键进行：先观察到按下才开始响应，否则短时间后视为过期。
        if !armed {
            match left_button_down() {
                Some(true) => armed = true,
                Some(false) if started.elapsed() > DRAG_ARM_TIMEOUT => {
                    cancel(&app);
                    break;
                }
                _ => continue,
            }
        }
        let Some((cursor, hit)) = locate(&app, &session.rects) else {
            continue;
        };
        let over_source = hit.as_ref().is_some_and(|h| h.0 == session.source);

        // 1) 目标窗口的落点高亮（插入线 / 分屏预览）。
        let target = hit
            .as_ref()
            .filter(|h| h.0 != session.source)
            .map(|h| h.0.clone());
        if target != last_target {
            if let Some(prev) = &last_target {
                let _ = app.emit_to(
                    prev.as_str(),
                    EVENT_DRAG_TARGET,
                    DragTargetEvent {
                        active: false,
                        x: 0.0,
                        y: 0.0,
                        source: session.source.clone(),
                    },
                );
            }
            last_target = target.clone();
        }
        if let (Some(t), Some((_, lx, ly))) = (&target, &hit) {
            let _ = app.emit_to(
                t.as_str(),
                EVENT_DRAG_TARGET,
                DragTargetEvent {
                    active: true,
                    x: *lx,
                    y: *ly,
                    source: session.source.clone(),
                },
            );
        }

        // 2) 指针离开源窗口后显示跟随预览（窗口外网页画不到）。
        if over_source {
            if image_visible {
                image_hide(&app, &image);
                image_visible = false;
            }
        } else if !image_visible || last_cursor != Some((cursor.x, cursor.y)) {
            image_show(&app, &image, cursor.x, cursor.y);
            image_visible = true;
        }
        last_cursor = Some((cursor.x, cursor.y));

        // 3) 左键松开：以系统按键状态为准（网页侧可能收不到 pointerup）。
        if session.track_button && left_button_down() == Some(false) {
            do_release(&app, &inner, &session);
            break;
        }
    }

    // 收尾：清掉目标窗口的高亮与预览图像。
    if let Some(prev) = last_target {
        let _ = app.emit_to(
            prev.as_str(),
            EVENT_DRAG_TARGET,
            DragTargetEvent {
                active: false,
                x: 0.0,
                y: 0.0,
                source: session.source.clone(),
            },
        );
    }
    image_destroy(&app, image);
    let mut current = inner.drag.lock();
    if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, &session)) {
        *current = None;
    }
}

// --- 跟随预览图像 -------------------------------------------------------------
// 所有原生调用都排到主线程执行：拖拽图像窗口属于创建它的线程，需要该线程泵消息。

type ImageSlot = Arc<Mutex<Option<native::DragImageNative>>>;

#[cfg(windows)]
fn image_create(app: &AppHandle, slot: ImageSlot, image: DragImage) {
    let _ = app.run_on_main_thread(move || {
        match native::DragImageNative::create(&image) {
            Ok(created) => *slot.lock() = Some(created),
            Err(e) => log::warn!("[tab-drag] 创建跟随预览图像失败（不影响拖拽）: {e}"),
        }
    });
}

#[cfg(not(windows))]
fn image_create(_app: &AppHandle, _slot: ImageSlot, _image: DragImage) {}

#[cfg(windows)]
fn image_show(app: &AppHandle, slot: &ImageSlot, x: f64, y: f64) {
    let slot = Arc::clone(slot);
    let _ = app.run_on_main_thread(move || {
        if let Some(image) = slot.lock().as_mut() {
            image.show_at(x, y);
        }
    });
}

#[cfg(not(windows))]
fn image_show(_app: &AppHandle, _slot: &ImageSlot, _x: f64, _y: f64) {}

#[cfg(windows)]
fn image_hide(app: &AppHandle, slot: &ImageSlot) {
    let slot = Arc::clone(slot);
    let _ = app.run_on_main_thread(move || {
        if let Some(image) = slot.lock().as_mut() {
            image.hide();
        }
    });
}

#[cfg(not(windows))]
fn image_hide(_app: &AppHandle, _slot: &ImageSlot) {}

#[cfg(windows)]
fn image_destroy(app: &AppHandle, slot: ImageSlot) {
    let _ = app.run_on_main_thread(move || {
        // Drop 里做真正的释放。
        *slot.lock() = None;
    });
}

#[cfg(not(windows))]
fn image_destroy(_app: &AppHandle, _slot: ImageSlot) {}

/// 左键当前是否按下。读不到（非 Windows）时返回 None：松手只由网页侧的
/// `tab_drag_release` 报告。
#[cfg(windows)]
fn left_button_down() -> Option<bool> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
    // 取最高位（当前是否按下）；最低位"自上次调用后是否按过"不可靠，不使用。
    let state = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) };
    Some((state as u16) & 0x8000 != 0)
}

#[cfg(not(windows))]
fn left_button_down() -> Option<bool> {
    None
}

#[cfg(windows)]
mod native {
    use base64::Engine;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
    };
    use windows::Win32::UI::Controls::{
        ImageList_Add, ImageList_BeginDrag, ImageList_Create, ImageList_Destroy,
        ImageList_DragEnter, ImageList_DragLeave, ImageList_DragMove, ImageList_EndDrag,
        HIMAGELIST, ILC_COLOR32, ILC_MASK, IMAGELIST_CREATION_FLAGS,
    };

    use super::DragImage;

    /// 系统拖拽图像（资源管理器拖文件时的那种）：一个置顶的分层窗口，
    /// 不抢焦点、不碰鼠标捕获，可以画在任何窗口之外。
    pub(super) struct DragImageNative {
        list: HIMAGELIST,
        color: HBITMAP,
        mask: HBITMAP,
        shown: bool,
    }

    // 句柄只在主线程上使用；跨线程传递的只是持有它的槽（Arc<Mutex<_>>）。
    unsafe impl Send for DragImageNative {}

    impl DragImageNative {
        pub(super) fn create(image: &DragImage) -> Result<Self, String> {
            let (w, h) = (image.width, image.height);
            if w <= 0 || h <= 0 || w > 2048 || h > 2048 {
                return Err(format!("图像尺寸非法: {w}x{h}"));
            }
            let rgba = base64::engine::general_purpose::STANDARD
                .decode(image.rgba.as_bytes())
                .map_err(|e| format!("rgba 解码失败: {e}"))?;
            let expected = (w as usize) * (h as usize) * 4;
            if rgba.len() != expected {
                return Err(format!(
                    "rgba 长度不符: 期望 {expected}，实际 {}",
                    rgba.len()
                ));
            }

            // 32bpp 自上而下的 DIB，字节序 BGRA。
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let color = unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
                .map_err(|e| format!("CreateDIBSection 失败: {e}"))?;
            // 失败路径的清理闭包：句柄类型是 Copy，move 进来后下面的失败分支才能
            // 各自销毁已创建的资源并返回。
            let failed = move |message: String| -> Result<Self, String> {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ::from(color));
                }
                Err(message)
            };
            if bits.is_null() {
                return failed("CreateDIBSection 没有返回像素缓冲".into());
            }

            // 单色掩码：1 = 透明（圆角外），0 = 不透明。透明度统一走掩码，alpha
            // 字节清零——否则带 alpha 的 32bpp 图像会被按逐像素 alpha 解释。
            let mask = match build_pixels(&rgba, bits, w, h) {
                Ok(mask) => mask,
                Err(e) => return failed(e),
            };
            let list = unsafe { ImageList_Create(w, h, IMAGELIST_CREATION_FLAGS(ILC_COLOR32.0 | ILC_MASK.0), 1, 1) };
            if list.0 == 0 {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ::from(mask));
                }
                return failed("ImageList_Create 失败".into());
            }
            let invalid = move |message: &str| -> Result<Self, String> {
                unsafe {
                    let _ = ImageList_Destroy(Some(list));
                    let _ = DeleteObject(HGDIOBJ::from(mask));
                }
                failed(message.into())
            };
            if unsafe { ImageList_Add(list, color, Some(mask)) } < 0 {
                return invalid("ImageList_Add 失败");
            }
            if !unsafe { ImageList_BeginDrag(list, 0, image.hot_x, image.hot_y) }.as_bool() {
                return invalid("ImageList_BeginDrag 失败");
            }
            Ok(Self {
                list,
                color,
                mask,
                shown: false,
            })
        }

        /// 显示并把热点对到屏幕坐标 (x, y)（物理像素）。
        pub(super) fn show_at(&mut self, x: f64, y: f64) {
            let (x, y) = (x.round() as i32, y.round() as i32);
            unsafe {
                if self.shown {
                    let _ = ImageList_DragMove(x, y);
                } else if ImageList_DragEnter(HWND::default(), x, y).as_bool() {
                    self.shown = true;
                }
            }
        }

        pub(super) fn hide(&mut self) {
            if !self.shown {
                return;
            }
            unsafe {
                let _ = ImageList_DragLeave(HWND::default());
            }
            self.shown = false;
        }
    }

    impl Drop for DragImageNative {
        fn drop(&mut self) {
            self.hide();
            unsafe {
                ImageList_EndDrag();
                let _ = ImageList_Destroy(Some(self.list));
                let _ = DeleteObject(HGDIOBJ::from(self.color));
                let _ = DeleteObject(HGDIOBJ::from(self.mask));
            }
        }
    }

    /// 把 RGBA 写进 DIB（转 BGRA、alpha 清零），同时生成单色掩码位图。
    fn build_pixels(rgba: &[u8], bits: *mut std::ffi::c_void, w: i32, h: i32) -> Result<HBITMAP, String> {
        let (w, h) = (w as usize, h as usize);
        // 掩码每行按 32 位对齐；默认全 1（透明），不透明的像素清零。
        let stride = (w + 31) / 32 * 4;
        let mut mask = vec![0xFFu8; stride * h];
        {
            let px = unsafe { std::slice::from_raw_parts_mut(bits as *mut u8, w * h * 4) };
            for y in 0..h {
                for x in 0..w {
                    let i = (y * w + x) * 4;
                    px[i] = rgba[i + 2];
                    px[i + 1] = rgba[i + 1];
                    px[i + 2] = rgba[i];
                    px[i + 3] = 0;
                    if rgba[i + 3] >= 128 {
                        mask[y * stride + x / 8] &= !(0x80 >> (x % 8));
                    }
                }
            }
        }
        let bitmap = unsafe { CreateBitmap(w as i32, h as i32, 1, 1, Some(mask.as_ptr() as *const _)) };
        if bitmap.0.is_null() {
            return Err("CreateBitmap（掩码）失败".into());
        }
        Ok(bitmap)
    }
}

#[cfg(not(windows))]
mod native {
    /// 非 Windows 平台没有跟随预览：槽里永远放不进图像。
    pub(super) struct DragImageNative;
}

// ---------------------------------------------------------------------------
// 命令
// ---------------------------------------------------------------------------

/// 拖拽进入激活状态：开始跟踪（源窗口由参数自动识别）。
///
/// `mouse = false`（触屏 / 触控笔）时不按系统左键状态判定松手：这些输入不改变
/// 左键状态，松手只由网页侧的 `tab_drag_release` 报告。
#[tauri::command]
pub async fn tab_drag_begin(
    window: WebviewWindow,
    state: State<'_, MultiWindow>,
    image: Option<DragImage>,
    mouse: Option<bool>,
) -> AppResult<()> {
    let track_button = mouse.unwrap_or(true);
    state.begin_drag(&window.app_handle(), window.label(), image, track_button);
    Ok(())
}

/// 网页侧已自行收尾（窗口内排序/分屏完成、取消）：结束跟踪。
#[tauri::command]
pub async fn tab_drag_end(window: WebviewWindow, state: State<'_, MultiWindow>) -> AppResult<()> {
    state.end_drag(window.label());
    Ok(())
}

/// 网页侧在窗口外收到了松手：立即判定落点并回 `tab-drag:release`。
#[tauri::command]
pub async fn tab_drag_release(
    window: WebviewWindow,
    state: State<'_, MultiWindow>,
) -> AppResult<()> {
    state.release_drag(window.app_handle(), window.label());
    Ok(())
}

/// 把页签拆成独立窗口（参考 Xshell）：在指针位置新建一个窗口，页签的连接不变。
///
/// 快照先存入交接表再建窗口——新窗口的网页一启动就在 [`window_take_handoff`]
/// 里取到，不存在"窗口已开、快照未到"的空窗期。
#[tauri::command]
pub async fn tab_detach(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, MultiWindow>,
    tabs: Vec<serde_json::Value>,
    anchor: Option<Anchor>,
    screen_x: f64,
    screen_y: f64,
) -> AppResult<String> {
    if tabs.is_empty() {
        return Err(AppError::InvalidInput("没有要移动的页签".into()));
    }
    let label = state.next_id(TERM_WINDOW_PREFIX);
    state.set_handoff(&label, tabs);

    // 尺寸沿用源窗口（逻辑像素），不小于主窗口配置的下限。源窗口最大化时
    // 不照搬整屏尺寸，用主窗口的默认大小（1200×800）。
    let src_scale = window.scale_factor().unwrap_or(1.0);
    let (logical_w, logical_h) = if window.is_maximized().unwrap_or(false) {
        (1200.0, 800.0)
    } else {
        let src = window.outer_size().map_err(AppError::Tauri)?;
        (src.width as f64 / src_scale, src.height as f64 / src_scale)
    };
    let logical_w = logical_w.max(TERM_WINDOW_MIN_W);
    let logical_h = logical_h.max(TERM_WINDOW_MIN_H);

    // async 命令：建窗口会阻塞到主线程把它创建出来，同步命令在主线程执行会死锁。
    let created = tauri::WebviewWindowBuilder::new(
        &app,
        label.as_str(),
        tauri::WebviewUrl::App("index.html".into()),
    )
    .title("X-Term")
    .decorations(false)
    .resizable(true)
    .min_inner_size(TERM_WINDOW_MIN_W, TERM_WINDOW_MIN_H)
    .inner_size(logical_w, logical_h)
    .visible(false)
    // 与主窗口配置一致（dragDropEnabled: false）。
    .drag_and_drop(false)
    .build();
    let new_window = match created {
        Ok(win) => win,
        Err(e) => {
            state.take_handoff(&label);
            return Err(AppError::Tauri(e));
        }
    };
    place_window(&new_window, anchor.unwrap_or_default(), screen_x, screen_y, logical_w, logical_h);
    let _ = new_window.show();
    let _ = new_window.set_focus();
    Ok(label)
}

/// 把新窗口放到指针处（拖动的页签正好落在指针下），并保证窗口没有被放到屏幕外。
fn place_window(
    window: &WebviewWindow,
    anchor: Anchor,
    cursor_x: f64,
    cursor_y: f64,
    logical_w: f64,
    logical_h: f64,
) {
    // 先粗略放到指针附近，让系统把窗口落到指针所在的显示器；跨不同缩放比例的
    // 显示器时窗口会收到 DPI 变更，之后再按它真实的缩放因子定尺寸和位置。
    let _ = window.set_position(PhysicalPosition::new(
        (cursor_x - anchor.x).round() as i32,
        (cursor_y - anchor.y).round() as i32,
    ));
    let scale = window.scale_factor().unwrap_or(1.0);
    let _ = window.set_size(PhysicalSize::new(
        (logical_w * scale).round() as u32,
        (logical_h * scale).round() as u32,
    ));

    let (mut x, mut y) = (cursor_x - anchor.x * scale, cursor_y - anchor.y * scale);
    if let Ok(Some(monitor)) = window.current_monitor() {
        let work = monitor.work_area();
        let (left, top) = (work.position.x as f64, work.position.y as f64);
        let (right, bottom) = (
            left + work.size.width as f64,
            top + work.size.height as f64,
        );
        // 至少留出标题栏和一段宽度在屏幕内，保证窗口还能被拖回来。
        x = clamp_at_least(x, left, right - 240.0 * scale);
        y = clamp_at_least(y, top, bottom - 60.0 * scale);
    }
    let _ = window.set_position(PhysicalPosition::new(x.round() as i32, y.round() as i32));
}

/// 把 `v` 限制在 `[min, max]` 内；工作区太小导致 max < min 时以 min 为准。
fn clamp_at_least(v: f64, min: f64, max: f64) -> f64 {
    v.max(min).min(max.max(min))
}

/// 把页签并入另一个窗口：转发给目标窗口，等它确认接管。
///
/// 返回 false 表示目标窗口没有接管（页面还没加载好 / 不在终端页），此时来源
/// 窗口保留页签——宁可拖不动，也不能让页签连同它的连接凭空消失。
#[tauri::command]
pub async fn tab_transfer(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, MultiWindow>,
    tabs: Vec<serde_json::Value>,
    target: String,
    x: f64,
    y: f64,
) -> AppResult<bool> {
    if tabs.is_empty() {
        return Err(AppError::InvalidInput("没有要移动的页签".into()));
    }
    let source = window.label().to_string();
    if target == source {
        return Err(AppError::InvalidInput("不能把页签移到来源窗口".into()));
    }
    if app.get_webview_window(&target).is_none() {
        return Ok(false);
    }
    let transfer_id = state.next_id("xfer-");
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    state.inner.transfers.lock().insert(transfer_id.clone(), tx);
    let payload = TabAdoptEvent {
        transfer_id: transfer_id.clone(),
        tabs,
        x,
        y,
        source,
    };
    if let Err(e) = app.emit_to(target.as_str(), EVENT_TAB_ADOPT, payload) {
        state.inner.transfers.lock().remove(&transfer_id);
        return Err(AppError::Tauri(e));
    }
    let acked = matches!(
        tokio::time::timeout(TRANSFER_ACK_TIMEOUT, rx).await,
        Ok(Ok(()))
    );
    if !acked {
        state.inner.transfers.lock().remove(&transfer_id);
    }
    Ok(acked)
}

/// 目标窗口的网页已接管页签：通知来源窗口可以移除本地页签了。
#[tauri::command]
pub async fn tab_adopted(transfer_id: String, state: State<'_, MultiWindow>) -> AppResult<()> {
    if let Some(tx) = state.inner.transfers.lock().remove(&transfer_id) {
        let _ = tx.send(());
    }
    Ok(())
}

/// 新窗口的网页启动时取走属于自己的页签快照（只取一次）。
#[tauri::command]
pub async fn window_take_handoff(
    window: WebviewWindow,
    state: State<'_, MultiWindow>,
) -> AppResult<Vec<serde_json::Value>> {
    Ok(state.take_handoff(window.label()))
}

/// 所有窗口仍在运行的会话数（终端连接 / 服务器监控 / 数据库连接）。
#[tauri::command]
pub async fn app_active_sessions(state: State<'_, AppState>) -> AppResult<ActiveSessions> {
    Ok(ActiveSessions {
        terminals: state.terminals.lock().len(),
        monitors: state.monitors.lock().len(),
        db: state.db_conns.lock().len(),
    })
}

/// 退出整个应用（所有窗口）。先通知各窗口冲刷未落盘的状态，再结束进程。
#[tauri::command]
pub async fn app_exit(app: AppHandle) -> AppResult<()> {
    let _ = app.emit(EVENT_EXIT_FLUSH, ());
    tokio::time::sleep(EXIT_FLUSH_WAIT).await;
    app.exit(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(label: &str, x: i32, y: i32, w: i32, h: i32, scale: f64) -> WinRect {
        WinRect {
            label: label.into(),
            x,
            y,
            w,
            h,
            scale,
        }
    }

    #[test]
    fn hit_in_converts_to_local_logical_coordinates() {
        let rects = [rect("main", 0, 0, 1920, 1040, 1.5), rect("term-1", 1920, 0, 1280, 720, 1.0)];
        let hit = hit_in(&rects, 960.0, 300.0).unwrap();
        assert_eq!(hit, ("main".to_string(), 640.0, 200.0));
        let hit = hit_in(&rects, 2000.0, 20.0).unwrap();
        assert_eq!(hit, ("term-1".to_string(), 80.0, 20.0));
    }

    #[test]
    fn hit_in_excludes_edges_outside_and_empty() {
        let rects = [rect("main", 10, 10, 100, 50, 1.0)];
        assert!(hit_in(&rects, 9.0, 20.0).is_none());
        assert!(hit_in(&rects, 110.0, 20.0).is_none());
        assert!(hit_in(&rects, 60.0, 60.0).is_none());
        assert!(hit_in(&rects, 10.0, 10.0).is_some());
        assert!(hit_in(&rects, 109.0, 59.0).is_some());
        assert!(hit_in(&[], 1.0, 1.0).is_none());
    }

    #[test]
    fn hit_in_prefers_earlier_window_on_overlap() {
        // 焦点顺序靠前的窗口排在前面：重叠区域里它才是用户看到的那个。
        let rects = [rect("term-1", 0, 0, 800, 600, 1.0), rect("main", 0, 0, 1200, 800, 1.0)];
        assert_eq!(hit_in(&rects, 100.0, 100.0).unwrap().0, "term-1");
    }

    #[test]
    fn release_event_classifies_the_drop() {
        let cursor = PhysicalPosition::new(1500.0, 700.0);
        let over_other = release_event("main", cursor, Some(("term-1".into(), 10.0, 20.0)));
        assert_eq!(over_other.kind, "window");
        assert_eq!(over_other.label.as_deref(), Some("term-1"));
        assert_eq!((over_other.x, over_other.y), (Some(10.0), Some(20.0)));

        let over_source = release_event("main", cursor, Some(("main".into(), 5.0, 5.0)));
        assert_eq!(over_source.kind, "source");
        assert!(over_source.label.is_none());

        let outside = release_event("main", cursor, None);
        assert_eq!(outside.kind, "outside");
        assert_eq!((outside.screen_x, outside.screen_y), (1500.0, 700.0));
    }

    #[test]
    fn clamp_keeps_value_visible_even_on_a_tiny_work_area() {
        assert_eq!(clamp_at_least(-50.0, 0.0, 1000.0), 0.0);
        assert_eq!(clamp_at_least(5000.0, 0.0, 1000.0), 1000.0);
        assert_eq!(clamp_at_least(400.0, 0.0, 1000.0), 400.0);
        // 工作区比"至少可见宽度"还小：不 panic，贴到左边界。
        assert_eq!(clamp_at_least(50.0, 0.0, -100.0), 0.0);
    }

    #[test]
    fn sessions_changed_payload_omits_nothing_and_serializes_camel_case() {
        let json = serde_json::to_string(&SessionsChangedEvent {
            deleted_session_id: Some("s-1".into()),
        })
        .unwrap();
        assert_eq!(json, r#"{"deletedSessionId":"s-1"}"#);
    }
}
