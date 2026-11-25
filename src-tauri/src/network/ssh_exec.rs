//! 在独立 SSH 连接上执行一次性远程命令并收集输出。
//!
//! 与 `mcp::exec` 的 `exec_ssh` 类似，但返回 stdout/stderr 的原始字节：
//! 端口扫描需要解析 nmap / python 输出，抓包则直接在 `capture.rs` 里流式处理
//! 二进制 pcap（本模块只服务扫描场景）。

use std::time::Duration;

use russh::{client::Handle, ChannelMsg, Sig};
use tokio_util::sync::CancellationToken;

use crate::error::{AppError, AppResult};
use crate::ssh::client::ClientHandler;

/// 打开命令通道的超时（半开连接时 `channel_open_session` 可能一直挂住）。
const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(20);
/// stdout 收集上限（nmap 5000 端口输出远小于此值）。
const MAX_STDOUT: usize = 8 * 1024 * 1024;
/// stderr 保留上限（只用于错误提示，保留尾部即可）。
const MAX_STDERR: usize = 64 * 1024;

/// 远程命令执行结果。
pub struct ExecOutcome {
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub exit_status: Option<u32>,
    pub cancelled: bool,
}

/// 执行命令并收集 stdout/stderr；`token` 置位时发送 SIGINT 并返回 cancelled。
pub async fn exec_collect(
    handle: &Handle<ClientHandler>,
    command: &str,
    token: &CancellationToken,
    timeout: Duration,
) -> AppResult<ExecOutcome> {
    let mut channel = tokio::time::timeout(CHANNEL_OPEN_TIMEOUT, handle.channel_open_session())
        .await
        .map_err(|_| AppError::Ssh("打开 SSH 命令通道超时".into()))?
        .map_err(|e| AppError::Ssh(format!("打开 SSH 命令通道失败: {}", e)))?;

    // want_reply=false：部分老交换机不回应 exec 的 channel reply，等 reply 会挂死
    // （与 monitor.rs / mcp 的既有做法一致）；ExitStatus 仍会通过 wait() 收到。
    channel
        .exec(false, command)
        .await
        .map_err(|e| AppError::Ssh(format!("发送远程命令失败: {}", e)))?;

    let deadline = tokio::time::Instant::now() + timeout;
    let mut stdout = Vec::new();
    let mut stderr = String::new();
    let mut exit_status = None;
    let mut cancelled = false;
    let mut overflow = false;

    loop {
        tokio::select! {
            _ = token.cancelled() => {
                cancelled = true;
                let _ = channel.signal(Sig::INT).await;
                break;
            }
            _ = tokio::time::sleep_until(deadline) => {
                let _ = channel.signal(Sig::INT).await;
                let _ = channel.close().await;
                return Err(AppError::Storage("远程命令执行超时".into()));
            }
            msg = channel.wait() => {
                match msg {
                    Some(ChannelMsg::Data { data }) => {
                        stdout.extend_from_slice(data.as_ref());
                        if stdout.len() > MAX_STDOUT {
                            overflow = true;
                            let _ = channel.signal(Sig::INT).await;
                            break;
                        }
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        append_limited(&mut stderr, &String::from_utf8_lossy(data.as_ref()));
                    }
                    Some(ChannelMsg::ExitStatus { exit_status: code }) => {
                        exit_status = Some(code);
                    }
                    Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                    Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                        append_limited(
                            &mut stderr,
                            &format!("远程命令被信号终止: {:?}", signal_name),
                        );
                        break;
                    }
                    _ => {}
                }
            }
        }
        if token.is_cancelled() {
            cancelled = true;
            let _ = channel.signal(Sig::INT).await;
            break;
        }
    }

    let _ = channel.close().await;

    if overflow {
        return Err(AppError::Storage(
            "远程命令输出过大（超过 8 MiB），请缩小扫描范围".into(),
        ));
    }

    Ok(ExecOutcome {
        stdout,
        stderr,
        exit_status,
        cancelled,
    })
}

/// 追加 stderr，并只保留尾部 `MAX_STDERR` 字节（按 UTF-8 边界截断）。
fn append_limited(dst: &mut String, text: &str) {
    dst.push_str(text);
    if dst.len() > MAX_STDERR {
        let mut cut = dst.len() - MAX_STDERR;
        while cut < dst.len() && !dst.is_char_boundary(cut) {
            cut += 1;
        }
        dst.drain(..cut);
    }
}
