//! 网络工具（端口扫描 / 远程抓包）的公共类型、参数校验与路径/命令辅助。
//!
//! 子模块：
//! - [`scan`]：本机 TCP 端口扫描 + 经 SSH 会话扫描
//! - [`capture`]：SSH 远程 tcpdump 抓包（pcap 落盘 + 实时摘要）
//! - [`pcap`]：增量 pcap 解析器（只做基础协议摘要，完整分析交给 Wireshark）
//! - [`ssh_exec`]：在独立 SSH 连接上执行一次性命令并收集输出

pub mod capture;
pub mod pcap;
pub mod scan;
pub mod ssh_exec;

use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};

/// 单次扫描允许的最大端口数（防止误填 1-65535 长时间占满连接）。
pub const MAX_SCAN_PORTS: usize = 5000;
/// 本机扫描并发上限。
pub const MAX_SCAN_CONCURRENCY: usize = 512;
/// SSH 扫描命令总超时。
pub const SSH_SCAN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

// ===========================================================================
// 扫描
// ===========================================================================

/// 端口扫描参数（前端 `network_scan_start` 的 params）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanParams {
    /// `local` = 从本机发起 TCP connect 扫描；`ssh` = 在所选 SSH 会话上扫描。
    pub mode: String,
    /// 目标主机名 / IP（SSH 模式同样在服务器侧解析）。
    pub host: String,
    /// 端口表达式，如 `22,80,8000-8100`。
    pub ports: String,
    /// 单端口连接超时（毫秒）。
    pub timeout_ms: u64,
    /// 本机扫描并发数。
    pub concurrency: usize,
    /// SSH 模式必填：saved session id。
    pub session_id: Option<String>,
}

/// 单个端口扫描结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanResult {
    pub host: String,
    pub port: u16,
    /// `open` | `closed` | `filtered` | `error`
    pub state: String,
    pub latency_ms: Option<u64>,
    pub detail: Option<String>,
}

/// 扫描任务最终结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanRunResult {
    pub results: Vec<ScanResult>,
    pub cancelled: bool,
}

/// 扫描过程中的内部事件（命令层转成 Tauri 事件）。
pub enum ScanEvent {
    Progress {
        completed: usize,
        total: usize,
        open: usize,
    },
    Open(ScanResult),
}

impl ScanParams {
    /// 校验参数并返回解析后的端口列表（已排序去重）。
    pub fn validate(&self) -> AppResult<Vec<u16>> {
        match self.mode.as_str() {
            "local" | "ssh" => {}
            other => {
                return Err(AppError::InvalidInput(format!(
                    "不支持的扫描模式 `{}`（可选 local / ssh）",
                    other
                )))
            }
        }
        validate_host(&self.host)?;
        let ports = parse_ports(&self.ports)?;
        if self.timeout_ms < 50 || self.timeout_ms > 10_000 {
            return Err(AppError::InvalidInput(
                "单端口超时需在 50-10000 毫秒之间".into(),
            ));
        }
        if self.concurrency == 0 || self.concurrency > MAX_SCAN_CONCURRENCY {
            return Err(AppError::InvalidInput(format!(
                "并发数需在 1-{} 之间",
                MAX_SCAN_CONCURRENCY
            )));
        }
        if self.mode == "ssh" {
            let id = self.session_id.as_deref().unwrap_or("").trim();
            if id.is_empty() {
                return Err(AppError::InvalidInput("SSH 扫描需要选择会话".into()));
            }
        }
        Ok(ports)
    }
}

/// 解析端口表达式：逗号/空白分隔，支持 `8000-8100`；去重排序并限制上限。
pub fn parse_ports(input: &str) -> AppResult<Vec<u16>> {
    let mut ports: Vec<u16> = Vec::new();
    for token in input.split(|c: char| c == ',' || c.is_whitespace()) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        if let Some((a, b)) = token.split_once('-') {
            let start: u32 = a
                .parse()
                .map_err(|_| AppError::InvalidInput(format!("端口范围不合法: `{}`", token)))?;
            let end: u32 = b
                .parse()
                .map_err(|_| AppError::InvalidInput(format!("端口范围不合法: `{}`", token)))?;
            if start == 0 || end == 0 || start > 65535 || end > 65535 || start > end {
                return Err(AppError::InvalidInput(format!(
                    "端口范围不合法: `{}`（需 1-65535 且起始不大于结束）",
                    token
                )));
            }
            ports.extend((start..=end).map(|p| p as u16));
        } else {
            let p: u32 = token
                .parse()
                .map_err(|_| AppError::InvalidInput(format!("端口不合法: `{}`", token)))?;
            if p == 0 || p > 65535 {
                return Err(AppError::InvalidInput(format!(
                    "端口不合法: `{}`（需 1-65535）",
                    token
                )));
            }
            ports.push(p as u16);
        }
        if ports.len() > MAX_SCAN_PORTS * 2 {
            return Err(AppError::InvalidInput(format!(
                "端口数量过多（上限 {}）",
                MAX_SCAN_PORTS
            )));
        }
    }
    if ports.is_empty() {
        return Err(AppError::InvalidInput("请输入要扫描的端口".into()));
    }
    ports.sort_unstable();
    ports.dedup();
    if ports.len() > MAX_SCAN_PORTS {
        return Err(AppError::InvalidInput(format!(
            "端口数量过多（{} 个，上限 {}）",
            ports.len(),
            MAX_SCAN_PORTS
        )));
    }
    Ok(ports)
}

/// 把已排序端口列表压缩成 `22,80,8000-8100`，用于 SSH 扫描命令。
pub fn compact_ports(ports: &[u16]) -> String {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < ports.len() {
        let start = ports[i];
        let mut end = start;
        while i + 1 < ports.len() && ports[i + 1] == end.saturating_add(1) {
            i += 1;
            end = ports[i];
        }
        if start == end {
            parts.push(start.to_string());
        } else {
            parts.push(format!("{}-{}", start, end));
        }
        i += 1;
    }
    parts.join(",")
}

/// 主机名校验：允许字母数字、`.` `-` `_` `:` `%`（IPv6 zone），拒绝 shell 元字符。
pub fn validate_host(host: &str) -> AppResult<()> {
    let h = host.trim();
    if h.is_empty() {
        return Err(AppError::InvalidInput("目标主机不能为空".into()));
    }
    if h.len() > 253 {
        return Err(AppError::InvalidInput("目标主机过长".into()));
    }
    if h.starts_with('-') {
        return Err(AppError::InvalidInput("目标主机不能以 - 开头".into()));
    }
    if !h
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '%'))
    {
        return Err(AppError::InvalidInput(
            "目标主机只能包含字母、数字和 . - _ : %".into(),
        ));
    }
    Ok(())
}

/// POSIX shell 单引号转义（用于把用户输入安全地拼进远程命令）。
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// ===========================================================================
// 抓包
// ===========================================================================

/// 远程抓包参数（前端 `network_capture_start` 的 params）。
///
/// 刻意不实现 `Debug`：`sudo_password` 是明文机密，避免误打日志。
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureParams {
    /// saved SSH session id（独立新建连接）。
    pub session_id: String,
    /// tcpdump 网卡，如 `any` / `eth0`。
    pub interface: String,
    /// BPF 过滤表达式（可空）。
    #[serde(default)]
    pub filter: String,
    /// 最多抓多少个包；0 = 不限。
    #[serde(default)]
    pub max_packets: u64,
    /// 是否通过 sudo 运行 tcpdump。
    #[serde(default)]
    pub use_sudo: bool,
    /// 本次 sudo 密码（仅本次使用，不落盘）；为空时用 `sudo -n`。
    #[serde(default)]
    pub sudo_password: Option<String>,
    /// 本地 pcap 保存路径（前端 save 对话框选择）。
    pub local_path: String,
}

impl CaptureParams {
    pub fn validate(&self) -> AppResult<()> {
        if self.session_id.trim().is_empty() {
            return Err(AppError::InvalidInput("抓包需要选择 SSH 会话".into()));
        }
        validate_interface(&self.interface)?;
        validate_filter(&self.filter)?;
        if self.max_packets > 1_000_000 {
            return Err(AppError::InvalidInput(
                "最大包数不能超过 1000000（0 表示不限）".into(),
            ));
        }
        if self.local_path.trim().is_empty() {
            return Err(AppError::InvalidInput("请选择 pcap 保存路径".into()));
        }
        if let Some(pw) = &self.sudo_password {
            if pw.len() > 256 {
                return Err(AppError::InvalidInput("sudo 密码过长".into()));
            }
            if pw.contains(['\n', '\r', '\0']) {
                return Err(AppError::InvalidInput("sudo 密码不能包含换行或 NUL".into()));
            }
        }
        Ok(())
    }
}

/// 网卡名只允许常见字符（随后仍会 shell 单引号转义）。
pub fn validate_interface(iface: &str) -> AppResult<()> {
    let s = iface.trim();
    if s.is_empty() {
        return Err(AppError::InvalidInput("抓包网卡不能为空".into()));
    }
    if s.len() > 64 {
        return Err(AppError::InvalidInput("抓包网卡名过长".into()));
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':' | '@'))
    {
        return Err(AppError::InvalidInput(
            "抓包网卡名只能包含字母、数字和 . _ - : @".into(),
        ));
    }
    Ok(())
}

/// BPF 过滤表达式按原样交给 tcpdump；这里只拦截控制字符和超长输入。
pub fn validate_filter(filter: &str) -> AppResult<()> {
    if filter.len() > 512 {
        return Err(AppError::InvalidInput(
            "抓包过滤表达式过长（上限 512）".into(),
        ));
    }
    if filter
        .chars()
        .any(|c| c.is_control() && c != ' ' && c != '\t')
    {
        return Err(AppError::InvalidInput(
            "抓包过滤表达式不能包含控制字符".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_port_list_and_ranges() {
        let ports = parse_ports("22, 80,8000-8002\n443").unwrap();
        assert_eq!(ports, vec![22, 80, 443, 8000, 8001, 8002]);
        assert_eq!(compact_ports(&ports), "22,80,443,8000-8002");
    }

    #[test]
    fn parse_ports_dedup_and_sort() {
        let ports = parse_ports("80,22,80,22").unwrap();
        assert_eq!(ports, vec![22, 80]);
    }

    #[test]
    fn parse_ports_rejects_invalid() {
        for bad in ["", "abc", "0", "65536", "10-5", "1-2-3", "-5"] {
            assert!(parse_ports(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn parse_ports_limit() {
        assert!(parse_ports("1-6000").is_err());
        assert!(parse_ports("1-5000").is_ok());
    }

    #[test]
    fn host_validation_rejects_shell_metachars() {
        assert!(validate_host("example.com").is_ok());
        assert!(validate_host("10.0.0.1").is_ok());
        assert!(validate_host("fd00::1").is_ok());
        assert!(validate_host("`id`").is_err());
        assert!(validate_host("a;rm -rf /").is_err());
        assert!(validate_host("a$(id)").is_err());
        assert!(validate_host("").is_err());
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("abc"), "'abc'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn interface_validation() {
        assert!(validate_interface("any").is_ok());
        assert!(validate_interface("eth0.100").is_ok());
        assert!(validate_interface("eth0; rm -rf /").is_err());
        assert!(validate_interface("").is_err());
    }
}
