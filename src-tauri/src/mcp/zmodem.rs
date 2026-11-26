//! MCP「终端标签页绑定」模式下的文件上传 / 下载（经 ZMODEM：sz / rz）。
//!
//! 到终端所在的主机只有 PTY，没有 SFTP；但终端本身已经支持 rz / sz（前端的
//! zmodem.js 检测并接管 ZMODEM 会话）。这里不解析协议，只把 MCP 的传输接到那套
//! 现成的逻辑上：
//!
//! 1. 后端登记一个「待认领」请求（终端实例 + 本地路径），再往终端里写入
//!    `sz -- <远端路径>`（下载）或 `sh -c 'cd <远端目录> && exec rz -y'`（上传），
//!    命令前先打印一个随机标记；
//! 2. 前端在该终端上检测到 ZMODEM 会话时用 [`take`] 认领请求——只有标记确实出现在
//!    终端输出里才认领，保证这次会话就是这条命令拉起来的（不是用户自己手敲的
//!    rz / sz）；认领后路径按请求来（不弹对话框），并回报「已开始」；
//! 3. 传输结束后前端用 [`report`] 回报结果，等待中的 [`download_file`] /
//!    [`upload_file`] 把它返回给 MCP 客户端。
//!
//! 两种等待各有超时：没人认领说明远端的 sz / rz 没跑起来（多半是没装 lrzsz，
//! 或路径不可访问），此时把终端输出尾部附在错误里；传输本身以 30 分钟兜底，
//! 期间终端标签页被关闭则立即失败。MCP 请求在传输中途被取消（客户端超时）时，
//! 往终端发 ZMODEM 中止序列：会话跑在前端、不会随请求一起消失，放着不管的话
//! 终端忙锁一释放，下一条写进终端的命令就成了 sz / rz 的输入。

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::error::{AppError, AppResult};
use crate::mcp::exec;
use crate::state::AppState;

/// 等前端认领（远端的 sz / rz 真正开始了 ZMODEM 会话）的上限。
const START_TIMEOUT: Duration = Duration::from_secs(20);
/// 整体传输的上限（兜底；前端另有 60 秒无数据中止与用户取消）。
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// 等待传输结束期间，检查终端是否还在的间隔。
const LIVENESS_POLL: Duration = Duration::from_secs(1);
/// 写入终端的确认超时（与 `exec_ssh_terminal` 一致）。
const WRITE_ACK_TIMEOUT: Duration = Duration::from_secs(15);

/// 传输方向。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// 远端 `sz` 发送、本机接收。
    Download,
    /// 远端 `rz` 接收、本机发送。
    Upload,
}

impl Direction {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "download" => Some(Self::Download),
            "upload" => Some(Self::Upload),
            _ => None,
        }
    }

    /// 远端需要安装的 lrzsz 程序名（报错提示用）。
    fn program(self) -> &'static str {
        match self {
            Self::Download => "sz",
            Self::Upload => "rz",
        }
    }
}

/// 前端认领请求时拿到的信息。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Claim {
    pub request_id: String,
    pub local_path: String,
    /// 上传时报价给远端的文件名（remotePath 的 basename）。
    pub remote_name: Option<String>,
}

/// 前端回报的传输结果。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    pub ok: bool,
    pub message: String,
    pub bytes: Option<u64>,
    /// 实际落盘的本地路径（下载时）。
    pub path: Option<String>,
}

struct Pending {
    instance_id: String,
    direction: Direction,
    claim: Claim,
    /// 写入命令之前终端的累计输出字节数：标记必须出现在它之后。
    base: usize,
    /// 这次请求的随机标记（命令前用 printf 打印到终端）。
    marker: String,
    /// 是否已被前端认领；认领后同一个请求不会再被第二次认领。
    claimed: bool,
    started_tx: Option<oneshot::Sender<()>>,
    done_tx: Option<oneshot::Sender<Outcome>>,
}

/// 待处理 / 进行中的传输请求（按 request_id 索引）。
///
/// 用同步锁：临界区里只有一次查找 / 插入，没有 await；[`TransferGuard`] 要在
/// Drop 里（不能 await）移除请求。
static PENDING: Lazy<parking_lot::Mutex<HashMap<String, Pending>>> =
    Lazy::new(|| parking_lot::Mutex::new(HashMap::new()));

fn with_pending<R>(f: impl FnOnce(&mut HashMap<String, Pending>) -> R) -> R {
    let mut pending = PENDING.lock();
    f(&mut pending)
}

/// `download_file`（终端绑定）：把终端当前所在主机上的一个文件下载到 X-Term
/// 所在主机。
pub async fn download_file(
    state: &AppState,
    instance_id: &str,
    remote_path: &str,
    local_path: &str,
) -> AppResult<String> {
    let remote_path = remote_path.trim();
    if remote_path.is_empty() {
        return Err(AppError::InvalidInput("remotePath 不能为空".into()));
    }
    // 本地目标先校验（父目录存在、不是应用自身的配置 / 数据目录），失败即早退，
    // 不占用终端。
    let local = PathBuf::from(local_path);
    if let Some(parent) = local.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            return Err(AppError::InvalidInput(format!(
                "本地目标目录 `{}` 不存在",
                parent.display()
            )));
        }
    }
    exec::ensure_local_write_allowed(state, &local)?;

    run(
        state,
        instance_id,
        Direction::Download,
        format!("sz -- {}", shell_quote(remote_path)),
        local_path.to_string(),
        None,
        format!("{remote_path} → {local_path}"),
    )
    .await
}

/// `upload_file`（终端绑定）：把 X-Term 所在主机的一个本地文件上传到终端当前
/// 所在的主机。
pub async fn upload_file(
    state: &AppState,
    instance_id: &str,
    remote_path: &str,
    local_path: &str,
) -> AppResult<String> {
    let remote_path = remote_path.trim();
    if remote_path.is_empty() {
        return Err(AppError::InvalidInput("remotePath 不能为空".into()));
    }
    if !PathBuf::from(local_path).is_file() {
        return Err(AppError::InvalidInput(format!(
            "本地文件 `{local_path}` 不存在或不是普通文件"
        )));
    }
    let (dir, name) = split_remote_path(remote_path)?;
    // `rz` 只能存到当前目录：交给 `sh -c` 在子进程里先 cd 到目标目录，结束后用户
    // 终端的当前目录不变。不写成 `(cd … && rz -y)`：终端当前的 shell 可能是 fish，
    // 括号在 fish 里是命令替换，rz 的协议帧会被吞掉、永远检测不到会话。
    // `-y` 覆盖同名文件（否则 rz 会停下来询问）。
    let script = shell_quote("cd \"$1\" && exec rz -y");
    run(
        state,
        instance_id,
        Direction::Upload,
        format!("sh -c {script} sh {}", shell_quote(&dir)),
        local_path.to_string(),
        Some(name),
        format!("{local_path} → {remote_path}"),
    )
    .await
}

/// 把远端目标路径拆成「目录 + 文件名」。没有目录部分的按当前目录处理；
/// 以 `/` 结尾的不是文件路径。
fn split_remote_path(path: &str) -> AppResult<(String, String)> {
    let name = path.rsplit('/').next().unwrap_or("");
    if name.is_empty() {
        return Err(AppError::InvalidInput(
            "remotePath 必须是文件路径（如 /opt/app/x.bin），不能以 / 结尾".into(),
        ));
    }
    let dir = match path.rfind('/') {
        // `/x`：目录是根。
        Some(0) => "/".to_string(),
        Some(i) => path[..i].to_string(),
        None => ".".to_string(),
    };
    Ok((dir, name.to_string()))
}

/// POSIX 单引号转义（路径含空格 / 特殊字符时不破坏命令）。
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 在真正的命令之前打印一行随机标记，再把它擦掉（光标上移一行、清除整行），
/// 终端上看不见。
///
/// 认领请求时以「标记出现在终端输出里」为准：只有这条命令真的被执行了（而不是
/// 被用户正在跑的 sz / rz 当成输入吞掉）才会有标记。标记通过 `%s` 传给 printf，
/// 命令回显里出现的是字面的 `XTZM%s`，不会和真正的输出混淆。
fn marker_command(marker: &str) -> String {
    format!(
        "printf '\\nXTZM%s\\n\\033[1A\\033[2K' {}",
        shell_quote(marker)
    )
}

/// 等待传输结束的三种结局。
enum WaitEnd {
    Done(Outcome),
    /// 传输期间终端标签页被关闭。
    TerminalGone,
    /// 超过整体超时。
    TimedOut,
}

/// 整个传输期间占用该终端（与 AI 助手可视化执行、`exec_ssh_terminal` 共用
/// 忙锁），依次经过：登记请求 → 写入命令 → 等认领 → 等结果。
async fn run(
    state: &AppState,
    instance_id: &str,
    direction: Direction,
    command: String,
    local_path: String,
    remote_name: Option<String>,
    summary: String,
) -> AppResult<String> {
    // 标记必须落在 `base` 之后的输出里：先记基准，再登记，最后才写命令——认领
    // 可能来得很快，登记时基准就得就位。
    let base = {
        let terminals = state.terminals.lock();
        match terminals.get(instance_id) {
            Some(t) => t.total_output_bytes(),
            None => {
                return Err(AppError::NotFound(format!(
                    "终端会话 {instance_id} 不存在或已断开（可能已关闭），请重新绑定终端标签页"
                )));
            }
        }
    };
    let Some(_busy) = state.try_lock_terminal(instance_id) else {
        return Err(AppError::InvalidInput(
            "该终端正有另一个命令（AI 助手或 MCP 调用）在执行，请稍后再试".into(),
        ));
    };

    let request_id = uuid::Uuid::new_v4().to_string();
    let marker: String = uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(12)
        .collect();
    let (started_rx, mut done_rx) = {
        let (started_tx, started_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        with_pending(|pending| {
            pending.insert(
                request_id.clone(),
                Pending {
                    instance_id: instance_id.to_string(),
                    direction,
                    claim: Claim {
                        request_id: request_id.clone(),
                        local_path,
                        remote_name,
                    },
                    base,
                    marker: marker.clone(),
                    claimed: false,
                    started_tx: Some(started_tx),
                    done_tx: Some(done_tx),
                },
            )
        });
        (started_rx, done_rx)
    };
    // 之后任何退出路径（含 MCP 请求被取消）都收掉这个请求；请求已被认领却没等到
    // 结果时，顺带中止终端里还在跑的传输。守卫先于 `_busy` 释放（声明在后）。
    let _guard = TransferGuard {
        request_id,
        state: state.clone(),
        instance_id: instance_id.to_string(),
    };

    let base = write_terminal(
        state,
        instance_id,
        &format!("{}; {command}", marker_command(&marker)),
    )
    .await?;

    // 1. 等前端认领：没人认领说明远端的 sz / rz 没跑起来。
    if !matches!(
        tokio::time::timeout(START_TIMEOUT, started_rx).await,
        Ok(Ok(()))
    ) {
        let tail = terminal_tail(state, instance_id, base).await;
        return Err(AppError::Ssh(format!(
            "{} 秒内没有开始 ZMODEM 传输：终端当前所在的主机可能没有安装 lrzsz 的 {}，\
             或路径不可访问。终端输出：\n{}",
            START_TIMEOUT.as_secs(),
            direction.program(),
            tail
        )));
    }

    // 2. 等传输结束；期间终端被关闭则立即失败。超时与中途被取消都由守卫收尾
    //    （向终端发中止序列）。
    let deadline = tokio::time::Instant::now() + TRANSFER_TIMEOUT;
    let mut tick = tokio::time::interval(LIVENESS_POLL);
    let ended = loop {
        tokio::select! {
            outcome = &mut done_rx => break WaitEnd::Done(match outcome {
                Ok(outcome) => outcome,
                // 发送端被丢弃（请求已从表里移除）：按未完成处理。
                Err(_) => Outcome {
                    ok: false,
                    message: "传输结果丢失".into(),
                    bytes: None,
                    path: None,
                },
            }),
            _ = tick.tick() => {
                if !exec::ssh_terminal_exists(state, instance_id) {
                    break WaitEnd::TerminalGone;
                }
                if tokio::time::Instant::now() >= deadline {
                    break WaitEnd::TimedOut;
                }
            }
        }
    };

    match ended {
        WaitEnd::Done(outcome) if outcome.ok => {
            let size = outcome
                .bytes
                .map(|n| format!("，{n} 字节"))
                .unwrap_or_default();
            Ok(format!("{}（{}{size}）", outcome.message, summary))
        }
        WaitEnd::Done(outcome) => Err(AppError::Ssh(format!("{}：{}", outcome.message, summary))),
        WaitEnd::TerminalGone => Err(AppError::Ssh(format!(
            "传输未完成：终端标签页已被关闭（{summary}）"
        ))),
        WaitEnd::TimedOut => Err(AppError::Ssh(format!(
            "传输超过 {} 分钟未结束，已中止（{summary}）",
            TRANSFER_TIMEOUT.as_secs() / 60
        ))),
    }
}

/// 请求的守卫：离开作用域时把请求从表里移除——包括 MCP 请求被取消、等待方在
/// await 点被丢弃的情况，请求不会留在表里成为没人认领的死条目。
///
/// 请求已被认领却没等到结果（传输中途客户端超时 / 取消、服务被停止、或整体
/// 超时）时，再往终端写一串 ZMODEM 中止序列：会话跑在前端，不会随请求一起
/// 消失；不中止的话它继续占着终端，而忙锁随即释放，下一条写进终端的命令就成了
/// sz / rz 的输入。
struct TransferGuard {
    request_id: String,
    state: AppState,
    instance_id: String,
}

impl Drop for TransferGuard {
    fn drop(&mut self) {
        if take_unfinished(&self.request_id) {
            abort_transfer(&self.state, &self.instance_id);
        }
    }
}

/// 移除请求；它是否「已认领却没等到结果」。
fn take_unfinished(request_id: &str) -> bool {
    with_pending(|pending| match pending.remove(request_id) {
        // 结果回报时 done_tx 已被取走；还在说明结果没来。
        Some(p) => p.claimed && p.done_tx.is_some(),
        None => false,
    })
}

/// 同步向终端写入 ZMODEM 中止序列（Drop 里不能 await，所以不等写确认）。
/// 16×CAN + 8×BS 与前端取消传输时发的完全一致：连续的 CAN 保证远端在任意解析
/// 状态下都能识别为取消，BS 擦掉回显的残留。
fn abort_transfer(state: &AppState, instance_id: &str) {
    let mut bytes = vec![0x18; 16];
    bytes.extend(std::iter::repeat_n(0x08, 8));
    let terminals = state.terminals.lock();
    // 终端已关闭（取不到）时无需中止：会话随连接一起结束。
    if let Some(t) = terminals.get(instance_id) {
        let _ = t.write(bytes).map(|()| {
            log::info!("[mcp] 传输请求已取消，已向终端 {instance_id} 发送 ZMODEM 中止序列");
        });
    }
}

/// 把一行命令写入终端 PTY，返回写入前的累计输出字节数（诊断窗口的基准）。
async fn write_terminal(state: &AppState, instance_id: &str, line: &str) -> AppResult<usize> {
    // 按终端编码设置转码（与 exec_ssh_terminal 一致）。
    let bytes = {
        let label = crate::config::settings_load_inner(state)
            .map(|s| s.terminal.encoding)
            .unwrap_or_default();
        crate::encoding::encode_input(&label, format!("{line}\n").as_bytes())
    };
    let (base, ack_rx) = {
        let terminals = state.terminals.lock();
        match terminals.get(instance_id) {
            Some(t) => {
                let base = t.total_output_bytes();
                match t.write_with_ack(bytes) {
                    Ok(rx) => (base, rx),
                    Err(e) => return Err(AppError::Ssh(format!("写入终端失败: {e}"))),
                }
            }
            None => return Err(AppError::NotFound(format!("终端会话 {instance_id} 已断开"))),
        }
    };
    match tokio::time::timeout(WRITE_ACK_TIMEOUT, ack_rx).await {
        Ok(Ok(())) => Ok(base),
        Ok(Err(_)) => Err(AppError::Ssh("终端 reader 已退出，写入未确认".into())),
        Err(_) => Err(AppError::Ssh(
            "写入终端超时（15 秒），终端可能已卡死，建议断开重连".into(),
        )),
    }
}

/// 终端自 `base` 之后的输出尾部（远端的 sz / rz 没跑起来时的诊断信息）。
async fn terminal_tail(state: &AppState, instance_id: &str, base: usize) -> String {
    let window = {
        let terminals = state.terminals.lock();
        match terminals.get(instance_id) {
            Some(t) => t.snapshot_after(base).0,
            None => String::new(),
        }
    };
    let cleaned = crate::utils::strip_ansi(&window);
    let tail: String = cleaned.chars().rev().take(300).collect();
    // 反转后取到的是「末尾 N 字符的倒序」，再倒回来。
    tail.chars().rev().collect::<String>().trim().to_string()
}

/// 自 `base` 之后该终端的输出里有没有这次请求的标记。
fn marker_printed(state: &AppState, pending: &Pending) -> bool {
    let terminals = state.terminals.lock();
    match terminals.get(pending.instance_id.as_str()) {
        Some(t) => t.snapshot_after(pending.base).0.contains(&pending.marker),
        None => false,
    }
}

/// 该终端上方向匹配、还没被认领的请求。
fn find_claimable<'a>(
    pending: &'a mut HashMap<String, Pending>,
    instance_id: &str,
    direction: Direction,
) -> Option<&'a mut Pending> {
    pending
        .values_mut()
        .find(|p| p.instance_id == instance_id && p.direction == direction && !p.claimed)
}

/// 前端在终端上检测到 ZMODEM 会话时调用：认领该终端上方向匹配的待处理请求。
///
/// 只认领「确实是这条命令拉起来的」会话：标记得出现在终端输出里。用户恰好在
/// 同一个终端上手敲了同方向的 rz / sz 时，登记的那行命令会被正在跑的传输当成
/// 输入吞掉、没有标记——这次会话不属于 MCP，不认领（返回 None，前端照常走
/// 交互流程），请求留给之后真正拉起来的会话，或者等到启动超时。
///
/// 同一请求只被认领一次。
pub fn take(state: &AppState, instance_id: &str, direction: &str) -> Option<Claim> {
    let direction = Direction::parse(direction)?;
    with_pending(|pending| {
        let entry = find_claimable(pending, instance_id, direction)?;
        let claim = entry.claim.clone();
        if marker_printed(state, entry) {
            entry.claimed = true;
            Some(claim)
        } else {
            None
        }
    })
}

/// 前端回报：`outcome` 为 None 表示已开始传输，否则是最终结果。返回是否命中
/// 待处理的请求。
pub fn report(request_id: &str, outcome: Option<Outcome>) -> bool {
    with_pending(|pending| {
        let Some(p) = pending.get_mut(request_id) else {
            return false;
        };
        // 「已开始」与「已结束」都放行等待方：结果先到（或前端没报开始）时不能让
        // 它卡在启动超时上。
        if let Some(tx) = p.started_tx.take() {
            let _ = tx.send(());
        }
        if let Some(outcome) = outcome {
            if let Some(tx) = p.done_tx.take() {
                let _ = tx.send(outcome);
            }
        }
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert_pending(request_id: &str, instance_id: &str, direction: Direction) {
        let (started_tx, _started_rx) = oneshot::channel();
        let (done_tx, _done_rx) = oneshot::channel();
        with_pending(|pending| {
            pending.insert(
                request_id.to_string(),
                Pending {
                    instance_id: instance_id.to_string(),
                    direction,
                    claim: Claim {
                        request_id: request_id.to_string(),
                        local_path: "C:/tmp/a.log".into(),
                        remote_name: None,
                    },
                    base: 0,
                    marker: "test-marker".into(),
                    claimed: false,
                    started_tx: Some(started_tx),
                    done_tx: Some(done_tx),
                },
            )
        });
    }

    /// 上传的远端路径拆成「目录 + 文件名」；以 / 结尾的不是文件路径。
    #[test]
    fn splits_upload_target_into_dir_and_name() {
        assert_eq!(
            split_remote_path("/opt/app/x.bin").unwrap(),
            ("/opt/app".to_string(), "x.bin".to_string())
        );
        // 没有目录部分：当前目录。
        assert_eq!(
            split_remote_path("x.bin").unwrap(),
            (".".to_string(), "x.bin".to_string())
        );
        // `/x`：目录是根。
        assert_eq!(
            split_remote_path("/x").unwrap(),
            ("/".to_string(), "x".to_string())
        );
        assert!(split_remote_path("/opt/app/").is_err());
        // 路径里的单引号按 POSIX 规则转义。
        assert_eq!(shell_quote("/a'b"), "'/a'\\''b'");
    }

    /// 上传命令交给 `sh -c`：不依赖终端当前 shell 的语法，目录作为参数传入。
    #[test]
    fn upload_command_runs_under_sh() {
        let script = shell_quote("cd \"$1\" && exec rz -y");
        let cmd = format!("sh -c {script} sh {}", shell_quote("/opt/my app"));
        assert_eq!(cmd, "sh -c 'cd \"$1\" && exec rz -y' sh '/opt/my app'");
    }

    /// 标记经 `%s` 传给 printf：命令回显里只有字面的 `XTZM%s`，不会冒充标记。
    #[test]
    fn marker_is_only_ever_printed_by_the_command() {
        let cmd = marker_command("ab12cd34ef56");
        assert!(cmd.starts_with("printf '\\nXTZM%s\\n\\033[1A\\033[2K' 'ab12cd34ef56'"));
        let echoed_format = cmd.split('\'').nth(1).unwrap();
        assert!(!echoed_format.contains("ab12cd34ef56"));
    }

    /// 可认领的请求：终端与方向都要匹配，且还没被认领过。
    #[test]
    fn claimable_request_matches_terminal_and_direction() {
        let mut pending = HashMap::new();
        {
            let (started_tx, _r) = oneshot::channel();
            let (done_tx, _r) = oneshot::channel();
            pending.insert(
                "req".to_string(),
                Pending {
                    instance_id: "term-a".into(),
                    direction: Direction::Download,
                    claim: Claim {
                        request_id: "req".into(),
                        local_path: "C:/tmp/a.log".into(),
                        remote_name: None,
                    },
                    base: 0,
                    marker: "m".into(),
                    claimed: false,
                    started_tx: Some(started_tx),
                    done_tx: Some(done_tx),
                },
            );
        }
        // 方向不符（远端跑的是 rz）/ 别的终端：不可认领。
        assert!(find_claimable(&mut pending, "term-a", Direction::Upload).is_none());
        assert!(find_claimable(&mut pending, "term-b", Direction::Download).is_none());
        // 匹配：可认领；认领之后不再可认领。
        find_claimable(&mut pending, "term-a", Direction::Download)
            .expect("应可认领")
            .claimed = true;
        assert!(find_claimable(&mut pending, "term-a", Direction::Download).is_none());
    }

    /// 登记的请求：回报开始与结果都能传到等待方；未知的 request_id 不命中。
    #[tokio::test]
    async fn pending_request_reports_pass_through() {
        let request_id = uuid::Uuid::new_v4().to_string();
        let (started_tx, started_rx) = oneshot::channel();
        let (done_tx, done_rx) = oneshot::channel();
        with_pending(|pending| {
            pending.insert(
                request_id.clone(),
                Pending {
                    instance_id: "term-report-test".into(),
                    direction: Direction::Download,
                    claim: Claim {
                        request_id: request_id.clone(),
                        local_path: "C:/tmp/a.log".into(),
                        remote_name: None,
                    },
                    base: 0,
                    marker: "test-marker".into(),
                    claimed: true,
                    started_tx: Some(started_tx),
                    done_tx: Some(done_tx),
                },
            )
        });

        // 回报「已开始」→ 等待方收到。
        assert!(report(&request_id, None));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), started_rx)
                .await
                .expect("应收到已开始")
                .is_ok()
        );

        // 回报结果 → 等待方收到；未知的 request_id 不命中。
        assert!(report(
            &request_id,
            Some(Outcome {
                ok: true,
                message: "下载完成".into(),
                bytes: Some(42),
                path: Some("C:/tmp/a.log".into()),
            })
        ));
        let outcome = tokio::time::timeout(Duration::from_secs(1), done_rx)
            .await
            .expect("应收到结果")
            .expect("发送端不应被丢弃");
        assert!(outcome.ok);
        assert_eq!(outcome.bytes, Some(42));
        assert!(!report("no-such-request", None));
        with_pending(|pending| {
            pending.remove(&request_id);
        });
    }

    /// 守卫离开作用域时移除请求：等待方被取消（在 await 点丢弃）也不留死条目。
    /// 只有「已认领却没等到结果」才算未完成——那才需要中止终端里的传输。
    #[test]
    fn guard_removes_request_and_flags_unfinished_transfer() {
        // 没被认领：不算未完成（远端的 rz / sz 根本没跑起来）。
        let unclaimed = uuid::Uuid::new_v4().to_string();
        insert_pending(&unclaimed, "term-guard-test", Direction::Upload);
        assert!(!take_unfinished(&unclaimed));
        assert!(with_pending(|pending| pending.get(&unclaimed).is_none()));

        // 已认领、结果未到：未完成。
        let unfinished = uuid::Uuid::new_v4().to_string();
        insert_pending(&unfinished, "term-guard-test", Direction::Upload);
        with_pending(|pending| pending.get_mut(&unfinished).unwrap().claimed = true);
        assert!(take_unfinished(&unfinished));
        // 已移除：之后的回报不命中。
        assert!(!report(&unfinished, None));

        // 已认领、结果已回报：不算未完成（守卫在正常收尾之后才释放）。
        let finished = uuid::Uuid::new_v4().to_string();
        insert_pending(&finished, "term-guard-test", Direction::Download);
        with_pending(|pending| pending.get_mut(&finished).unwrap().claimed = true);
        assert!(report(
            &finished,
            Some(Outcome {
                ok: true,
                message: "下载成功".into(),
                bytes: None,
                path: None,
            })
        ));
        assert!(!take_unfinished(&finished));

        assert!(!take_unfinished("no-such-request"));
    }
}
