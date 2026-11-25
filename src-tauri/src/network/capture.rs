//! SSH 远程 tcpdump 抓包：stdout 是 pcap 二进制，stderr 是 tcpdump 日志。
//!
//! - 抓包使用独立 SSH 连接（通过保存的会话配置解析凭据），不接管已打开终端。
//! - 可选 sudo：无密码用 `sudo -n`；输入密码用 `sudo -S -p ''`，密码只写
//!   channel stdin、用完立即 zeroize，绝不写日志/磁盘。
//! - 停止：先发 SIGINT 让 tcpdump flush pcap，最多等 3 秒，再 close/disconnect。

use std::time::{Duration, Instant};

use russh::{client::Handle, ChannelMsg, Sig};
use tauri::AppHandle;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use zeroize::{Zeroize, Zeroizing};

use super::{pcap::PcapParser, shell_quote, validate_filter, validate_interface, CaptureParams};
use crate::error::{AppError, AppResult};
use crate::events::{
    self, NetworkCaptureLogEvent, NetworkCapturePacketsEvent, NetworkCaptureStateEvent,
    NETWORK_CAPTURE_LOG, NETWORK_CAPTURE_PACKETS, NETWORK_CAPTURE_STATE,
};
use crate::ssh::client::ClientHandler;
use crate::state::AppState;

const CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(20);
const STDIN_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// 停止时等待 tcpdump 处理 SIGINT / flush pcap 的时长。
const STOP_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
/// 报文摘要批量发送阈值（条数 / 时间）。
const PACKET_BATCH: usize = 50;
const PACKET_FLUSH_INTERVAL: Duration = Duration::from_millis(200);
/// stderr 单行上限。
const MAX_LOG_LINE: usize = 2048;

/// 组装好的远程命令 + 需要写入 stdin 的内容（sudo 密码）。
pub struct CaptureCommand {
    pub command: String,
    pub stdin: Option<Vec<u8>>,
}

/// 根据参数构造 tcpdump 命令（测试可直接验证）。
pub fn build_command(params: &CaptureParams) -> AppResult<CaptureCommand> {
    validate_interface(&params.interface)?;
    validate_filter(&params.filter)?;

    let password = params.sudo_password.as_deref().filter(|p| !p.is_empty());
    let mut command = String::new();
    if params.use_sudo {
        if password.is_some() {
            command.push_str("sudo -S -p '' -- ");
        } else {
            command.push_str("sudo -n -- ");
        }
    }
    command.push_str("tcpdump -i ");
    command.push_str(&shell_quote(params.interface.trim()));
    // -nn 不做名称解析；-s 0 抓完整包；-U 逐包 flush；-w - 写 stdout（pcap）。
    command.push_str(" -nn -s 0 -U -w -");
    if params.max_packets > 0 {
        command.push_str(&format!(" -c {}", params.max_packets));
    }
    let filter = params.filter.trim();
    if !filter.is_empty() {
        command.push(' ');
        command.push_str(&shell_quote(filter));
    }

    let stdin = if params.use_sudo {
        password.map(|p| format!("{}\n", p).into_bytes())
    } else {
        None
    };
    Ok(CaptureCommand { command, stdin })
}

/// 抓包结束状态（命令层据此发送最终 state 事件）。
pub struct CaptureEnd {
    pub state: String,
    pub message: Option<String>,
    pub packets: u64,
    pub bytes: u64,
}

/// 执行抓包任务；文件由命令层提前 create（路径错误可在 start 时立即返回）。
pub async fn run_capture(
    mut params: CaptureParams,
    capture_id: String,
    file: tokio::fs::File,
    token: CancellationToken,
    state: AppState,
    app: AppHandle,
) {
    let path = params.local_path.clone();
    let result = run_capture_inner(&mut params, &capture_id, file, &token, &state, &app).await;
    match result {
        Ok(end) => emit_state(
            &app,
            &capture_id,
            &end.state,
            end.packets,
            end.bytes,
            &path,
            end.message.as_deref(),
        ),
        Err(e) => {
            log::warn!("[network] 抓包 {} 失败: {}", capture_id, e);
            emit_state(
                &app,
                &capture_id,
                "error",
                0,
                0,
                &path,
                Some(&e.to_string()),
            );
        }
    }
    state.network_captures.lock().remove(&capture_id);
}

async fn run_capture_inner(
    params: &mut CaptureParams,
    capture_id: &str,
    mut file: tokio::fs::File,
    token: &CancellationToken,
    state: &AppState,
    app: &AppHandle,
) -> AppResult<CaptureEnd> {
    let cmd = build_command(params)?;
    // 原始 String 里的密码用完立刻抹掉；stdin 的副本放到 Zeroizing 里。
    if let Some(mut pw) = params.sudo_password.take() {
        pw.zeroize();
    }
    let stdin = cmd.stdin.map(Zeroizing::new);

    let session_id = params.session_id.trim();
    let session = {
        let conn = state.conn()?;
        crate::storage::sessions_repo::get_session(&conn, session_id)?
            .ok_or_else(|| AppError::NotFound(format!("会话 {} 不存在", session_id)))?
    };
    if !session.protocol.is_empty() && session.protocol != "ssh" {
        return Err(AppError::InvalidInput("抓包只能选择 SSH 协议会话".into()));
    }
    let resolved = crate::commands::session::resolve_session_credential(&session, state)?;
    let handle: Handle<ClientHandler> = crate::ssh::client::connect_direct(
        &session.host,
        session.port,
        &session.username,
        &session.id,
        resolved.auth_method,
        state.clone(),
    )
    .await?;

    let mut channel = tokio::time::timeout(CHANNEL_OPEN_TIMEOUT, handle.channel_open_session())
        .await
        .map_err(|_| AppError::Ssh("打开抓包通道超时".into()))?
        .map_err(|e| AppError::Ssh(format!("打开抓包通道失败: {}", e)))?;

    channel
        .exec(false, cmd.command.as_str())
        .await
        .map_err(|e| AppError::Ssh(format!("启动远程 tcpdump 失败: {}", e)))?;

    // sudo -S 从 stdin 读密码；写完立即关闭 stdin（tcpdump 不读 stdin）。
    if let Some(data) = stdin.as_ref() {
        tokio::time::timeout(STDIN_WRITE_TIMEOUT, channel.data(data.as_slice()))
            .await
            .map_err(|_| AppError::Ssh("写入 sudo 密码超时".into()))?
            .map_err(|e| AppError::Ssh(format!("写入 sudo 密码失败: {}", e)))?;
    }
    // 密码已写入 channel：立即 zeroize 内存副本，避免抓包期间长期驻留。
    drop(stdin);
    let _ = tokio::time::timeout(STDIN_WRITE_TIMEOUT, channel.eof()).await;

    emit_state(app, capture_id, "running", 0, 0, &params.local_path, None);

    let mut parser = PcapParser::new();
    let mut pending: Vec<String> = Vec::new();
    let mut last_flush = Instant::now();
    let mut stderr_buf = String::new();
    let mut stderr_tail = String::new();
    let mut bytes = 0u64;
    let mut exit_status: Option<u32> = None;
    let mut stop_requested = false;
    // 停止后最多再 drain 3 秒；停止前该分支被 `if stop_requested` 禁用。
    let mut drain_deadline = tokio::time::Instant::now() + Duration::from_secs(24 * 60 * 60);
    let mut write_error: Option<String> = None;

    loop {
        tokio::select! {
            _ = token.cancelled(), if !stop_requested => {
                stop_requested = true;
                let _ = channel.signal(Sig::INT).await;
                drain_deadline = tokio::time::Instant::now() + STOP_DRAIN_TIMEOUT;
            }
            _ = tokio::time::sleep_until(drain_deadline), if stop_requested => {
                break;
            }
            _ = tokio::time::sleep(PACKET_FLUSH_INTERVAL), if !pending.is_empty() => {
                flush_packets(app, capture_id, &mut pending, parser.packet_count(), bytes);
                last_flush = Instant::now();
            }
            msg = channel.wait() => {
                match msg {
                    Some(ChannelMsg::Data { data }) => {
                        let chunk = data.as_ref();
                        bytes += chunk.len() as u64;
                        if let Err(e) = file.write_all(chunk).await {
                            write_error = Some(format!("写入 pcap 失败: {}", e));
                            break;
                        }
                        pending.extend(parser.feed(chunk));
                        if let Some(w) = parser.take_warning() {
                            emit_log(app, capture_id, &w);
                        }
                        if pending.len() >= PACKET_BATCH
                            || last_flush.elapsed() >= PACKET_FLUSH_INTERVAL
                        {
                            flush_packets(app, capture_id, &mut pending, parser.packet_count(), bytes);
                            last_flush = Instant::now();
                        }
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        let text = String::from_utf8_lossy(data.as_ref());
                        stderr_buf.push_str(&text);
                        append_tail(&mut stderr_tail, &text);
                        for line in drain_log_lines(&mut stderr_buf) {
                            emit_log(app, capture_id, &line);
                        }
                    }
                    Some(ChannelMsg::ExitStatus { exit_status: code }) => {
                        exit_status = Some(code);
                    }
                    Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => break,
                    _ => {}
                }
            }
        }
    }

    flush_packets(app, capture_id, &mut pending, parser.packet_count(), bytes);
    for line in drain_log_lines(&mut stderr_buf) {
        emit_log(app, capture_id, &line);
    }
    if !stderr_buf.trim().is_empty() {
        emit_log(app, capture_id, stderr_buf.trim());
    }
    let _ = file.flush().await;
    let _ = channel.close().await;
    let _ = tokio::time::timeout(
        DISCONNECT_TIMEOUT,
        handle.disconnect(russh::Disconnect::ByApplication, "bye", "en"),
    )
    .await;

    if let Some(e) = write_error {
        return Ok(CaptureEnd {
            state: "error".into(),
            message: Some(e),
            packets: parser.packet_count(),
            bytes,
        });
    }

    if stop_requested {
        return Ok(CaptureEnd {
            state: "stopped".into(),
            message: None,
            packets: parser.packet_count(),
            bytes,
        });
    }

    if exit_status.is_some_and(|code| code != 0) {
        let tail = if !stderr_tail.trim().is_empty() {
            stderr_tail.trim().to_string()
        } else if !stderr_buf.trim().is_empty() {
            stderr_buf.trim().to_string()
        } else {
            format!("tcpdump 退出码 {}", exit_status.unwrap_or_default())
        };
        return Ok(CaptureEnd {
            state: "error".into(),
            message: Some(tail),
            packets: parser.packet_count(),
            bytes,
        });
    }

    Ok(CaptureEnd {
        state: "done".into(),
        message: None,
        packets: parser.packet_count(),
        bytes,
    })
}

fn emit_state(
    app: &AppHandle,
    capture_id: &str,
    state: &str,
    packets: u64,
    bytes: u64,
    path: &str,
    message: Option<&str>,
) {
    events::emit(
        app,
        NETWORK_CAPTURE_STATE,
        NetworkCaptureStateEvent {
            capture_id: capture_id.to_string(),
            state: state.to_string(),
            packets,
            bytes,
            path: path.to_string(),
            message: message.map(|m| m.to_string()),
        },
    );
}

fn emit_log(app: &AppHandle, capture_id: &str, line: &str) {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        return;
    }
    let line = if line.len() > MAX_LOG_LINE {
        let mut cut = MAX_LOG_LINE;
        while cut > 0 && !line.is_char_boundary(cut) {
            cut -= 1;
        }
        &line[..cut]
    } else {
        line
    };
    events::emit(
        app,
        NETWORK_CAPTURE_LOG,
        NetworkCaptureLogEvent {
            capture_id: capture_id.to_string(),
            line: line.to_string(),
        },
    );
}

fn flush_packets(
    app: &AppHandle,
    capture_id: &str,
    pending: &mut Vec<String>,
    packets: u64,
    bytes: u64,
) {
    if pending.is_empty() {
        return;
    }
    let batch = std::mem::take(pending);
    events::emit(
        app,
        NETWORK_CAPTURE_PACKETS,
        NetworkCapturePacketsEvent {
            capture_id: capture_id.to_string(),
            packets: batch,
            total_packets: packets,
            bytes,
        },
    );
}

/// 从 stderr 缓冲中取出完整行；无换行的超长片段也及时吐出。
fn drain_log_lines(buf: &mut String) -> Vec<String> {
    let mut lines = Vec::new();
    while let Some(pos) = buf.find('\n') {
        let line: String = buf.drain(..=pos).collect();
        let line = line.trim_end_matches(['\r', '\n']).to_string();
        if !line.is_empty() {
            lines.push(line);
        }
    }
    if buf.len() > MAX_LOG_LINE {
        lines.push(std::mem::take(buf));
    }
    lines
}

/// stderr 尾部（用于最终错误提示，独立于会被逐行取走的 stderr_buf）。
fn append_tail(dst: &mut String, text: &str) {
    const TAIL_CAP: usize = 4096;
    dst.push_str(text);
    if dst.len() > TAIL_CAP {
        let mut cut = dst.len() - TAIL_CAP;
        while cut < dst.len() && !dst.is_char_boundary(cut) {
            cut += 1;
        }
        dst.drain(..cut);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> CaptureParams {
        CaptureParams {
            session_id: "s1".into(),
            interface: "any".into(),
            filter: "tcp port 80".into(),
            max_packets: 100,
            use_sudo: false,
            sudo_password: None,
            local_path: "C:/tmp/a.pcap".into(),
        }
    }

    #[test]
    fn command_plain() {
        let cmd = build_command(&params()).unwrap();
        assert!(cmd.command.starts_with("tcpdump -i 'any'"));
        assert!(cmd.command.contains("-c 100"));
        assert!(cmd.command.ends_with("'tcp port 80'"));
        assert!(cmd.stdin.is_none());
    }

    #[test]
    fn command_sudo_with_password() {
        let p = CaptureParams {
            use_sudo: true,
            sudo_password: Some("p@ss word".into()),
            ..params()
        };
        let cmd = build_command(&p).unwrap();
        assert!(cmd.command.starts_with("sudo -S -p '' -- tcpdump"));
        assert_eq!(cmd.stdin.unwrap(), b"p@ss word\n".to_vec());
    }

    #[test]
    fn command_sudo_without_password_uses_n() {
        let p = CaptureParams {
            use_sudo: true,
            sudo_password: None,
            ..params()
        };
        let cmd = build_command(&p).unwrap();
        assert!(cmd.command.starts_with("sudo -n -- tcpdump"));
        assert!(cmd.stdin.is_none());
    }

    #[test]
    fn command_quotes_filter_with_single_quote() {
        let p = CaptureParams {
            filter: "tcp port 80 and host 1.1.1.1'x".into(),
            ..params()
        };
        let cmd = build_command(&p).unwrap();
        assert!(cmd.command.contains("'tcp port 80 and host 1.1.1.1'\\''x'"));
    }

    #[test]
    fn rejects_bad_interface() {
        let p = CaptureParams {
            interface: "any; rm -rf /".into(),
            ..params()
        };
        assert!(build_command(&p).is_err());
    }

    #[test]
    fn log_line_drain() {
        let mut buf = "a\r\nb\npartial".to_string();
        let lines = drain_log_lines(&mut buf);
        assert_eq!(lines, vec!["a", "b"]);
        assert_eq!(buf, "partial");
    }
}
