//! 端口扫描：本机 TCP connect 扫描 + 经 SSH 会话扫描。
//!
//! 本机模式不依赖外部工具；SSH 模式优先 nmap（`-sT` 普通用户即可），
//! 目标机没有 nmap 时回退 python3 的并发 socket 脚本。所有用户输入在拼接
//! 远程命令前都经过端口解析 / 主机字符校验 / 单引号转义。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use futures::{stream, StreamExt};
use tauri::AppHandle;
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

use super::{
    compact_ports, shell_quote, ssh_exec::exec_collect, validate_host, ScanEvent, ScanParams,
    ScanResult, ScanRunResult, SSH_SCAN_TIMEOUT,
};
use crate::error::{AppError, AppResult};
use crate::events::{
    self, NetworkScanProgressEvent, NetworkScanResultEvent, NETWORK_SCAN_PROGRESS,
    NETWORK_SCAN_RESULT,
};
use crate::state::AppState;

/// 执行一次扫描并推送进度/开放端口事件；最终 done 事件由命令层发送。
pub async fn run_scan(
    params: ScanParams,
    scan_id: String,
    token: CancellationToken,
    app: AppHandle,
    state: AppState,
) -> AppResult<ScanRunResult> {
    let ports = params.validate()?;
    let total = ports.len();
    emit_progress(&app, &scan_id, 0, total, 0);

    match params.mode.as_str() {
        "local" => {
            let ip = resolve_host(&params.host).await?;
            let timeout = Duration::from_millis(params.timeout_ms);
            let (results, cancelled) = scan_local(
                ip,
                &params.host,
                &ports,
                timeout,
                params.concurrency,
                &token,
                |ev| match ev {
                    ScanEvent::Progress {
                        completed,
                        total,
                        open,
                    } => emit_progress(&app, &scan_id, completed, total, open),
                    ScanEvent::Open(result) => emit_result(&app, &scan_id, result),
                },
            )
            .await;
            Ok(ScanRunResult { results, cancelled })
        }
        "ssh" => {
            let (mut results, cancelled) = scan_remote(&params, &ports, &token, &state).await?;
            // 远程解析器只负责端口/状态；展示用的目标主机统一回填。
            for result in &mut results {
                if result.host.is_empty() {
                    result.host = params.host.trim().to_string();
                }
            }
            let open = results.iter().filter(|r| r.state == "open").count();
            for result in results.iter().filter(|r| r.state == "open") {
                emit_result(&app, &scan_id, result.clone());
            }
            emit_progress(&app, &scan_id, results.len(), total, open);
            Ok(ScanRunResult { results, cancelled })
        }
        other => Err(AppError::InvalidInput(format!(
            "不支持的扫描模式 `{}`",
            other
        ))),
    }
}

/// 本机 TCP connect 扫描。返回全部结果与是否被取消。
///
/// `on_event` 只在主循环里调用（不在并发 future 内），因此无需 Send/Sync 约束。
pub async fn scan_local<F>(
    ip: IpAddr,
    host: &str,
    ports: &[u16],
    timeout: Duration,
    concurrency: usize,
    token: &CancellationToken,
    mut on_event: F,
) -> (Vec<ScanResult>, bool)
where
    F: FnMut(ScanEvent),
{
    let total = ports.len();
    let mut results = Vec::with_capacity(total);
    let mut completed = 0usize;
    let mut open = 0usize;
    let throttle = events::ProgressThrottle::new();

    let connect_stream = stream::iter(ports.iter().copied())
        .map(|port| {
            let token = token.clone();
            async move {
                if token.is_cancelled() {
                    return None;
                }
                let start = Instant::now();
                let connect =
                    tokio::time::timeout(timeout, TcpStream::connect(SocketAddr::new(ip, port)));
                let outcome = tokio::select! {
                    _ = token.cancelled() => return None,
                    r = connect => r,
                };
                let latency_ms = start.elapsed().as_millis() as u64;
                Some(match outcome {
                    Ok(Ok(_stream)) => ScanResult {
                        host: host.to_string(),
                        port,
                        state: "open".into(),
                        latency_ms: Some(latency_ms),
                        detail: None,
                    },
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => ScanResult {
                        host: host.to_string(),
                        port,
                        state: "closed".into(),
                        latency_ms: Some(latency_ms),
                        detail: None,
                    },
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::TimedOut => ScanResult {
                        host: host.to_string(),
                        port,
                        state: "filtered".into(),
                        latency_ms: Some(latency_ms),
                        detail: None,
                    },
                    Ok(Err(e)) => ScanResult {
                        host: host.to_string(),
                        port,
                        state: "error".into(),
                        latency_ms: Some(latency_ms),
                        detail: Some(e.to_string()),
                    },
                    Err(_) => ScanResult {
                        host: host.to_string(),
                        port,
                        state: "filtered".into(),
                        latency_ms: Some(latency_ms),
                        detail: None,
                    },
                })
            }
        })
        .buffer_unordered(concurrency.max(1));

    tokio::pin!(connect_stream);
    while let Some(item) = connect_stream.next().await {
        if token.is_cancelled() {
            break;
        }
        let Some(result) = item else { continue };
        completed += 1;
        if result.state == "open" {
            open += 1;
            on_event(ScanEvent::Open(result.clone()));
        }
        results.push(result);
        if throttle.allow(completed >= total) {
            on_event(ScanEvent::Progress {
                completed,
                total,
                open,
            });
        }
    }

    let cancelled = token.is_cancelled();
    if cancelled {
        on_event(ScanEvent::Progress {
            completed,
            total,
            open,
        });
    }
    (results, cancelled)
}

/// 解析主机（IP 直接使用；域名交给系统解析，优先 IPv4，避免双栈主机只扫到
/// 不可达的 IPv6 地址）。
async fn resolve_host(host: &str) -> AppResult<IpAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ip);
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, 0))
        .await
        .map_err(|e| AppError::Storage(format!("解析主机 `{}` 失败: {}", host, e)))?
        .collect();
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| addrs.first())
        .map(|addr| addr.ip())
        .ok_or_else(|| AppError::Storage(format!("主机 `{}` 没有可用地址", host)))
}

/// 经 SSH 会话扫描：独立建连 → nmap（缺失时 python3 回退）→ 解析输出。
async fn scan_remote(
    params: &ScanParams,
    ports: &[u16],
    token: &CancellationToken,
    state: &AppState,
) -> AppResult<(Vec<ScanResult>, bool)> {
    let session_id = params.session_id.as_deref().unwrap_or("").trim();
    let session = {
        let conn = state.conn()?;
        crate::storage::sessions_repo::get_session(&conn, session_id)?
            .ok_or_else(|| AppError::NotFound(format!("会话 {} 不存在", session_id)))?
    };
    if !session.protocol.is_empty() && session.protocol != "ssh" {
        return Err(AppError::InvalidInput(
            "SSH 扫描只能选择 SSH 协议会话".into(),
        ));
    }
    let resolved = crate::commands::session::resolve_session_credential(&session, state)?;
    let handle = crate::ssh::client::connect_direct(
        &session.host,
        session.port,
        &session.username,
        &session.id,
        resolved.auth_method,
        state.clone(),
    )
    .await?;

    let inner = scan_remote_inner(&handle, params, ports, token).await;
    // 扫描使用的是独立连接：无论成功失败都主动断开，避免残留。
    let _ = tokio::time::timeout(
        Duration::from_secs(3),
        handle.disconnect(russh::Disconnect::ByApplication, "bye", "en"),
    )
    .await;
    inner
}

async fn scan_remote_inner(
    handle: &russh::client::Handle<crate::ssh::client::ClientHandler>,
    params: &ScanParams,
    ports: &[u16],
    token: &CancellationToken,
) -> AppResult<(Vec<ScanResult>, bool)> {
    validate_host(&params.host)?;
    let ports_spec = compact_ports(ports);

    // 1) nmap（TCP connect 扫描，-Pn 跳过主机发现，-T4 控制节奏）。
    let nmap_cmd = format!(
        "nmap -Pn -n -sT -T4 -p {} -oG - {}",
        shell_quote(&ports_spec),
        shell_quote(params.host.trim())
    );
    let nmap = exec_collect(handle, &nmap_cmd, token, SSH_SCAN_TIMEOUT).await?;
    if nmap.cancelled {
        return Ok((Vec::new(), true));
    }

    if missing_tool(&nmap, "nmap") {
        // 2) python3 回退（目标机常见，无需 root）。
        let py_cmd = format!(
            "python3 -c {} {} {} {}",
            shell_quote(PY_SCAN_SCRIPT),
            shell_quote(params.host.trim()),
            shell_quote(&ports_spec),
            params.timeout_ms
        );
        let py = exec_collect(handle, &py_cmd, token, SSH_SCAN_TIMEOUT).await?;
        if py.cancelled {
            return Ok((Vec::new(), true));
        }
        if missing_tool(&py, "python3") || py.exit_status == Some(127) {
            return Err(AppError::Storage(
                "服务器未安装 nmap 或 python3；SSH 扫描需要其中之一（可改用本机扫描）".into(),
            ));
        }
        let results = parse_python_output(&py.stdout, ports, &py.stderr)?;
        return Ok((results, false));
    }

    let results = parse_nmap_output(&nmap.stdout, &nmap.stderr, ports)?;
    Ok((results, false))
}

/// 命令是否因可执行文件不存在而失败（exit 127 / "not found" 且提到工具名）。
fn missing_tool(out: &super::ssh_exec::ExecOutcome, tool: &str) -> bool {
    if out.exit_status == Some(127) {
        return true;
    }
    let low = out.stderr.to_lowercase();
    low.contains(tool)
        && (low.contains("not found")
            || low.contains("command not found")
            || low.contains("no such file"))
}

/// 解析 nmap `-oG` 输出；未列出的端口按 `Ignored State` 标记 filtered/closed。
fn parse_nmap_output(stdout: &[u8], stderr: &str, requested: &[u16]) -> AppResult<Vec<ScanResult>> {
    let text = String::from_utf8_lossy(stdout);
    let wanted: std::collections::HashSet<u16> = requested.iter().copied().collect();
    let mut found: HashMap<u16, String> = HashMap::new();
    // nmap 把未逐条列出的端口汇总为 `Ignored State: filtered (N)` / closed。
    let mut ignored_state: Option<String> = None;
    let mut host_down = false;

    for line in text.lines() {
        if line.contains("Status: Down") {
            host_down = true;
        }
        if let Some(idx) = line.find("Ignored State: ") {
            let rest = &line[idx + "Ignored State: ".len()..];
            if let Some(state) = rest.split_whitespace().next() {
                if !state.is_empty() {
                    ignored_state = Some(normalize_nmap_state(state));
                }
            }
        }
        let Some(idx) = line.find("Ports: ") else {
            continue;
        };
        let rest = &line[idx + "Ports: ".len()..];
        let rest = rest.split('\t').next().unwrap_or(rest);
        for token in rest.split(',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            let mut parts = token.split('/');
            let Some(port) = parts.next().and_then(|p| p.parse::<u16>().ok()) else {
                continue;
            };
            let Some(state) = parts.next() else { continue };
            if !wanted.contains(&port) {
                continue;
            }
            found.insert(port, normalize_nmap_state(state));
        }
    }

    if found.is_empty() {
        if host_down {
            return Err(AppError::Storage(
                "目标主机不可达（nmap Status: Down）".into(),
            ));
        }
        // 所有端口都被 nmap 汇总为 filtered 时没有 Ports 明细，仍应返回结果。
        if ignored_state.is_none() {
            let stderr = stderr.trim();
            return Err(AppError::Storage(if stderr.is_empty() {
                "nmap 未返回端口结果".to_string()
            } else {
                format!("nmap 扫描失败: {}", stderr)
            }));
        }
    }

    let missing_state = ignored_state.unwrap_or_else(|| "closed".to_string());
    let mut results: Vec<ScanResult> = requested
        .iter()
        .map(|&port| {
            let state = found
                .get(&port)
                .cloned()
                .unwrap_or_else(|| missing_state.clone());
            ScanResult {
                host: String::new(),
                port,
                state,
                latency_ms: None,
                detail: None,
            }
        })
        .collect();
    results.sort_by_key(|r| r.port);
    Ok(results)
}

fn normalize_nmap_state(state: &str) -> String {
    match state {
        "open" => "open".into(),
        "closed" => "closed".into(),
        "filtered" | "open|filtered" | "unfiltered" => "filtered".into(),
        other => other.to_string(),
    }
}

/// 解析 python 回退脚本输出：每行 `port state`。
fn parse_python_output(
    stdout: &[u8],
    requested: &[u16],
    stderr: &str,
) -> AppResult<Vec<ScanResult>> {
    let text = String::from_utf8_lossy(stdout);
    let wanted: std::collections::HashSet<u16> = requested.iter().copied().collect();
    let mut found: HashMap<u16, String> = HashMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(port) = parts.next().and_then(|p| p.parse::<u16>().ok()) else {
            continue;
        };
        let Some(state) = parts.next() else { continue };
        if wanted.contains(&port) {
            found.insert(port, state.to_string());
        }
    }
    if found.is_empty() {
        let stderr = stderr.trim();
        return Err(AppError::Storage(if stderr.is_empty() {
            "远程扫描未返回结果（python3 脚本无输出）".to_string()
        } else {
            format!("远程扫描失败: {}", stderr)
        }));
    }
    let mut results: Vec<ScanResult> = requested
        .iter()
        .map(|&port| ScanResult {
            host: String::new(),
            port,
            state: found.get(&port).cloned().unwrap_or_else(|| "error".into()),
            latency_ms: None,
            detail: found.get(&port).is_none().then(|| "无结果".to_string()),
        })
        .collect();
    results.sort_by_key(|r| r.port);
    Ok(results)
}

fn emit_progress(app: &AppHandle, scan_id: &str, completed: usize, total: usize, open: usize) {
    events::emit(
        app,
        NETWORK_SCAN_PROGRESS,
        NetworkScanProgressEvent {
            scan_id: scan_id.to_string(),
            completed,
            total,
            open,
        },
    );
}

fn emit_result(app: &AppHandle, scan_id: &str, result: ScanResult) {
    events::emit(
        app,
        NETWORK_SCAN_RESULT,
        NetworkScanResultEvent {
            scan_id: scan_id.to_string(),
            result,
        },
    );
}

/// python3 回退脚本（刻意不使用单引号，便于外层 POSIX 单引号包裹）。
const PY_SCAN_SCRIPT: &str = r#"
import socket,sys,concurrent.futures
host=sys.argv[1]
ports=[]
for part in sys.argv[2].split(","):
    if not part:
        continue
    if "-" in part:
        a,b=part.split("-",1)
        ports.extend(range(int(a),int(b)+1))
    else:
        ports.append(int(part))
timeout=float(sys.argv[3])/1000.0
try:
    socket.getaddrinfo(host,None)
except OSError as e:
    sys.stderr.write("DNS_ERROR "+str(e)+"\n")
    sys.exit(1)
def check(p):
    try:
        s=socket.create_connection((host,p),timeout)
        s.close()
        return str(p)+" open"
    except socket.timeout:
        return str(p)+" filtered"
    except OSError:
        return str(p)+" closed"
with concurrent.futures.ThreadPoolExecutor(max_workers=100) as ex:
    for r in ex.map(check,ports):
        print(r)
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nmap_output_parsing_marks_missing_filtered() {
        let stdout = b"# Nmap 7.94 scan initiated\nHost: 10.0.0.5 ()\tStatus: Up\tPorts: 22/open/tcp//ssh///, 80/closed/tcp//http///\tIgnored State: filtered (2)\n";
        let results = parse_nmap_output(stdout, "", &[22, 80, 443, 8080]).unwrap();
        assert_eq!(results.len(), 4);
        assert_eq!(results[0].port, 22);
        assert_eq!(results[0].state, "open");
        assert_eq!(results[1].state, "closed");
        assert_eq!(results[2].state, "filtered");
        assert_eq!(results[3].state, "filtered");
    }

    #[test]
    fn python_output_parsing() {
        let stdout = b"22 open\n80 closed\n443 filtered\n";
        let results = parse_python_output(stdout, &[22, 80, 443], "").unwrap();
        assert_eq!(results[0].state, "open");
        assert_eq!(results[1].state, "closed");
        assert_eq!(results[2].state, "filtered");
    }

    #[test]
    fn nmap_host_down_reports_error() {
        let stdout = b"Host: 10.0.0.5 ()\tStatus: Down\n";
        let err = parse_nmap_output(stdout, "", &[22]).unwrap_err();
        assert!(err.to_string().contains("不可达"));
    }

    #[test]
    fn nmap_all_filtered_returns_ports() {
        let stdout = b"Host: 10.0.0.5 ()\tStatus: Up\tPorts: \tIgnored State: filtered (3)\n";
        let results = parse_nmap_output(stdout, "", &[22, 80, 443]).unwrap();
        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|r| r.state == "filtered"));
    }

    #[tokio::test]
    async fn local_scan_detects_open_port() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = CancellationToken::new();
        let (results, cancelled) = scan_local(
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "127.0.0.1",
            &[port],
            Duration::from_millis(500),
            4,
            &token,
            |_| {},
        )
        .await;
        assert!(!cancelled);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].state, "open");
        drop(listener);
    }

    #[tokio::test]
    async fn local_scan_cancel_stops_early() {
        let token = CancellationToken::new();
        token.cancel();
        let (results, cancelled) = scan_local(
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            "127.0.0.1",
            &[1, 2, 3, 4, 5],
            Duration::from_millis(100),
            2,
            &token,
            |_| {},
        )
        .await;
        assert!(cancelled);
        assert!(results.is_empty());
    }
}
