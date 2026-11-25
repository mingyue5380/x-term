//! 增量 pcap 解析器：把 `tcpdump -w -` 的 stdout 字节流切成报文并生成摘要。
//!
//! 只支持 classic pcap（tcpdump `-w -` 的输出格式），不解析 pcapng。链路层
//! 支持 Ethernet、Linux SLL / SLL2、raw IP、Null；网络层解析 IPv4/IPv6 及
//! TCP/UDP/ICMP/ARP。解析失败或未知协议时降级为 `len=N` 摘要，原始字节仍
//! 完整写入本地 pcap 文件。

use std::net::{Ipv4Addr, Ipv6Addr};

/// 单条记录最大长度（snaplen=0 也不会超过几十 KB；防止异常服务器撑爆内存）。
const MAX_RECORD: usize = 4 * 1024 * 1024;
/// 摘要最大长度（防止极端报文把 IPC/UI 拖垮）。
const MAX_SUMMARY: usize = 512;

#[derive(Debug, Clone, Copy)]
struct PcapHeader {
    little_endian: bool,
    nanos: bool,
    link_type: u32,
}

/// 增量 pcap 解析状态。
#[derive(Debug)]
pub struct PcapParser {
    buf: Vec<u8>,
    header: Option<PcapHeader>,
    unsupported: bool,
    warning: Option<String>,
    packets: u64,
}

impl PcapParser {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            header: None,
            unsupported: false,
            warning: None,
            packets: 0,
        }
    }

    pub fn packet_count(&self) -> u64 {
        self.packets
    }

    /// 取出一次性的解析告警（格式不支持等）。
    pub fn take_warning(&mut self) -> Option<String> {
        self.warning.take()
    }

    /// 喂入一段 stdout 字节，返回本次能完整解析出的报文摘要。
    pub fn feed(&mut self, data: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        if self.unsupported {
            return out;
        }
        self.buf.extend_from_slice(data);

        if self.header.is_none() {
            if self.buf.len() < 24 {
                return out;
            }
            let magic = u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
            let (little_endian, nanos) = match magic {
                0xa1b2_c3d4 => (false, false),
                0xd4c3_b2a1 => (true, false),
                0xa1b2_3c4d => (false, true),
                0x4d3c_b2a1 => (true, true),
                0x0a0d_0d0a => {
                    self.unsupported = true;
                    self.warning =
                        Some("抓包数据是 pcapng 格式，实时摘要不可用；pcap 文件仍会保存".into());
                    self.buf.clear();
                    return out;
                }
                _ => {
                    self.unsupported = true;
                    self.warning = Some(format!(
                        "无法识别的 pcap 魔数 0x{:08x}，实时摘要不可用；pcap 文件仍会保存",
                        magic
                    ));
                    self.buf.clear();
                    return out;
                }
            };
            let link_type = read_u32(&self.buf[20..24], little_endian);
            self.header = Some(PcapHeader {
                little_endian,
                nanos,
                link_type,
            });
            self.buf.drain(..24);
        }

        let Some(header) = self.header else {
            return out;
        };
        loop {
            if self.buf.len() < 16 {
                break;
            }
            let ts_sec = read_u32(&self.buf[0..4], header.little_endian);
            let ts_frac = read_u32(&self.buf[4..8], header.little_endian);
            let incl_len = read_u32(&self.buf[8..12], header.little_endian) as usize;
            if incl_len > MAX_RECORD {
                self.unsupported = true;
                self.warning = Some(format!(
                    "pcap 记录长度 {} 超出上限 {}，停止实时解析；pcap 文件仍会保存",
                    incl_len, MAX_RECORD
                ));
                self.buf.clear();
                break;
            }
            if self.buf.len() < 16 + incl_len {
                break;
            }
            let packet = self.buf[16..16 + incl_len].to_vec();
            self.buf.drain(..16 + incl_len);
            self.packets += 1;
            let ts = format_ts(ts_sec, ts_frac, header.nanos);
            let summary = summarize(header.link_type, &packet, &ts);
            out.push(truncate_summary(summary));
        }
        out
    }
}

impl Default for PcapParser {
    fn default() -> Self {
        Self::new()
    }
}

fn read_u32(bytes: &[u8], little: bool) -> u32 {
    let b = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if little {
        u32::from_le_bytes(b)
    } else {
        u32::from_be_bytes(b)
    }
}

fn be16(bytes: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([bytes[off], bytes[off + 1]])
}

fn format_ts(sec: u32, frac: u32, nanos: bool) -> String {
    let micros = if nanos { frac / 1000 } else { frac };
    chrono::DateTime::<chrono::Utc>::from_timestamp(sec as i64, micros.saturating_mul(1000))
        .map(|dt| dt.format("%H:%M:%S%.6f").to_string())
        .unwrap_or_else(|| format!("{}.{:06}", sec, micros))
}

fn truncate_summary(mut s: String) -> String {
    if s.len() > MAX_SUMMARY {
        let mut cut = MAX_SUMMARY;
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push('…');
    }
    s
}

/// 生成一条报文摘要；无法识别时返回长度/链路类型信息。
fn summarize(link_type: u32, data: &[u8], ts: &str) -> String {
    match link_type {
        1 => summarize_ethernet(data, ts),
        113 => {
            if data.len() < 16 {
                return fallback(data, link_type, ts);
            }
            let ether_type = be16(data, 14);
            summarize_network(ether_type, data, 16, ts)
                .unwrap_or_else(|| fallback(data, link_type, ts))
        }
        276 => {
            // Linux cooked v2: 20 字节头，protocol 在偏移 0。
            if data.len() < 20 {
                return fallback(data, link_type, ts);
            }
            let ether_type = be16(data, 0);
            summarize_network(ether_type, data, 20, ts)
                .unwrap_or_else(|| fallback(data, link_type, ts))
        }
        0 => {
            // BSD loopback: 4 字节地址族。
            if data.len() < 4 {
                return fallback(data, link_type, ts);
            }
            let fam_le = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            let family = if fam_le <= 30 {
                fam_le
            } else {
                u32::from_be_bytes([data[0], data[1], data[2], data[3]])
            };
            match family {
                2 => summarize_network(0x0800, data, 4, ts)
                    .unwrap_or_else(|| fallback(data, link_type, ts)),
                10 | 24 | 28 | 30 => summarize_network(0x86DD, data, 4, ts)
                    .unwrap_or_else(|| fallback(data, link_type, ts)),
                _ => fallback(data, link_type, ts),
            }
        }
        101 | 12 | 228 => {
            if data.is_empty() {
                return fallback(data, link_type, ts);
            }
            let ether_type = if data[0] >> 4 == 6 { 0x86DD } else { 0x0800 };
            summarize_network(ether_type, data, 0, ts)
                .unwrap_or_else(|| fallback(data, link_type, ts))
        }
        _ => fallback(data, link_type, ts),
    }
}

fn fallback(data: &[u8], link_type: u32, ts: &str) -> String {
    format!("{ts}  len={} link={}", data.len(), link_type)
}

fn summarize_ethernet(data: &[u8], ts: &str) -> String {
    if data.len() < 14 {
        return fallback(data, 1, ts);
    }
    let mut off = 14usize;
    let mut ether_type = be16(data, 12);
    // VLAN / QinQ 标签（0x8100 / 0x88a8 / 0x9100）。
    while matches!(ether_type, 0x8100 | 0x88a8 | 0x9100) {
        if data.len() < off + 4 {
            return fallback(data, 1, ts);
        }
        ether_type = be16(data, off + 2);
        off += 4;
    }
    summarize_network(ether_type, data, off, ts).unwrap_or_else(|| fallback(data, 1, ts))
}

fn summarize_network(ether_type: u16, data: &[u8], off: usize, ts: &str) -> Option<String> {
    match ether_type {
        0x0800 => summarize_ipv4(data, off, ts),
        0x86DD => summarize_ipv6(data, off, ts),
        0x0806 => summarize_arp(data, off, ts),
        _ => None,
    }
}

fn summarize_ipv4(data: &[u8], off: usize, ts: &str) -> Option<String> {
    if data.len() < off + 20 {
        return None;
    }
    let vihl = data[off];
    if vihl >> 4 != 4 {
        return None;
    }
    let ihl = ((vihl & 0x0f) as usize) * 4;
    if ihl < 20 || data.len() < off + ihl {
        return None;
    }
    let total_len = be16(data, off + 2) as usize;
    let flags_frag = be16(data, off + 6);
    let proto = data[off + 9];
    let src = Ipv4Addr::new(
        data[off + 12],
        data[off + 13],
        data[off + 14],
        data[off + 15],
    );
    let dst = Ipv4Addr::new(
        data[off + 16],
        data[off + 17],
        data[off + 18],
        data[off + 19],
    );
    if flags_frag & 0x1fff != 0 {
        return Some(format!(
            "{ts}  {src} > {dst}  IPv4 frag proto {proto} len {total_len}"
        ));
    }
    let tr = off + ihl;
    match proto {
        6 => summarize_tcp_transport(
            &format!("{src}"),
            &format!("{dst}"),
            data,
            tr,
            total_len.saturating_sub(ihl),
            ts,
        ),
        17 => summarize_udp_transport(
            &format!("{src}"),
            &format!("{dst}"),
            data,
            tr,
            total_len.saturating_sub(ihl),
            ts,
        ),
        1 => {
            if data.len() < tr + 2 {
                return None;
            }
            Some(format!(
                "{ts}  {src} > {dst}  ICMP {} len {total_len}",
                icmp_name(data[tr])
            ))
        }
        _ => Some(format!(
            "{ts}  {src} > {dst}  IPv4 proto {proto} len {total_len}"
        )),
    }
}

fn summarize_ipv6(data: &[u8], off: usize, ts: &str) -> Option<String> {
    if data.len() < off + 40 {
        return None;
    }
    if data[off] >> 4 != 6 {
        return None;
    }
    let payload_len = be16(data, off + 4) as usize;
    let total_len = 40 + payload_len;
    let mut next_header = data[off + 6];
    let src = Ipv6Addr::from(<[u8; 16]>::try_from(&data[off + 8..off + 24]).ok()?);
    let dst = Ipv6Addr::from(<[u8; 16]>::try_from(&data[off + 24..off + 40]).ok()?);
    let mut cur = off + 40;
    // 跳过常见扩展头（hop-by-hop / routing / dest options / fragment / AH）。
    for _ in 0..8 {
        match next_header {
            0 | 43 | 60 => {
                if data.len() < cur + 2 {
                    return None;
                }
                let len = (data[cur + 1] as usize + 1) * 8;
                cur = cur.saturating_add(len);
                if data.len() <= cur {
                    return None;
                }
                next_header = data[cur];
                cur += 1;
            }
            44 => {
                cur = cur.saturating_add(8);
                if data.len() <= cur {
                    return None;
                }
                next_header = data[cur];
                cur += 1;
            }
            51 => {
                if data.len() < cur + 2 {
                    return None;
                }
                let len = (data[cur + 1] as usize + 2) * 4;
                cur = cur.saturating_add(len);
                if data.len() <= cur {
                    return None;
                }
                next_header = data[cur];
                cur += 1;
            }
            _ => break,
        }
    }
    match next_header {
        6 => summarize_tcp_transport(
            &src.to_string(),
            &dst.to_string(),
            data,
            cur,
            total_len.saturating_sub(40),
            ts,
        ),
        17 => summarize_udp_transport(
            &src.to_string(),
            &dst.to_string(),
            data,
            cur,
            total_len.saturating_sub(40),
            ts,
        ),
        58 => {
            if data.len() < cur + 2 {
                return None;
            }
            Some(format!(
                "{ts}  {src} > {dst}  ICMPv6 {} len {total_len}",
                icmpv6_name(data[cur])
            ))
        }
        _ => Some(format!(
            "{ts}  {src} > {dst}  IPv6 next {next_header} len {total_len}"
        )),
    }
}

fn summarize_tcp_transport(
    src: &str,
    dst: &str,
    data: &[u8],
    tr: usize,
    l4_len: usize,
    ts: &str,
) -> Option<String> {
    if data.len() < tr + 14 {
        return None;
    }
    let sp = be16(data, tr);
    let dp = be16(data, tr + 2);
    let doff = ((data[tr + 12] >> 4) as usize) * 4;
    let payload = l4_len.saturating_sub(doff);
    Some(format!(
        "{ts}  {src}:{sp} > {dst}:{dp}  TCP [{}] len {payload}",
        tcp_flags(data[tr + 13])
    ))
}

fn summarize_udp_transport(
    src: &str,
    dst: &str,
    data: &[u8],
    tr: usize,
    l4_len: usize,
    ts: &str,
) -> Option<String> {
    if data.len() < tr + 8 {
        return None;
    }
    let sp = be16(data, tr);
    let dp = be16(data, tr + 2);
    Some(format!("{ts}  {src}:{sp} > {dst}:{dp}  UDP len {l4_len}"))
}

fn tcp_flags(flags: u8) -> String {
    let mut v = Vec::new();
    if flags & 0x01 != 0 {
        v.push("FIN");
    }
    if flags & 0x02 != 0 {
        v.push("SYN");
    }
    if flags & 0x04 != 0 {
        v.push("RST");
    }
    if flags & 0x08 != 0 {
        v.push("PSH");
    }
    if flags & 0x10 != 0 {
        v.push("ACK");
    }
    if flags & 0x20 != 0 {
        v.push("URG");
    }
    if flags & 0x40 != 0 {
        v.push("ECE");
    }
    if flags & 0x80 != 0 {
        v.push("CWR");
    }
    if v.is_empty() {
        ".".to_string()
    } else {
        v.join(",")
    }
}

fn icmp_name(kind: u8) -> &'static str {
    match kind {
        0 => "echo-reply",
        3 => "unreachable",
        5 => "redirect",
        8 => "echo-request",
        11 => "time-exceeded",
        _ => "other",
    }
}

fn icmpv6_name(kind: u8) -> &'static str {
    match kind {
        1 => "unreachable",
        2 => "packet-too-big",
        3 => "time-exceeded",
        128 => "echo-request",
        129 => "echo-reply",
        133 => "router-solicitation",
        134 => "router-advertisement",
        135 => "neighbor-solicitation",
        136 => "neighbor-advertisement",
        _ => "other",
    }
}

fn summarize_arp(data: &[u8], off: usize, ts: &str) -> Option<String> {
    if data.len() < off + 28 {
        return None;
    }
    let op = be16(data, off + 6);
    let sender = Ipv4Addr::new(
        data[off + 14],
        data[off + 15],
        data[off + 16],
        data[off + 17],
    );
    let target = Ipv4Addr::new(
        data[off + 24],
        data[off + 25],
        data[off + 26],
        data[off + 27],
    );
    let op_name = match op {
        1 => "who-has",
        2 => "is-at",
        _ => "op",
    };
    Some(format!("{ts}  ARP {op_name} {sender} > {target}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcap_le(link_type: u32, ts_sec: u32, packet: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&0xa1b2_c3d4u32.to_le_bytes());
        v.extend_from_slice(&2u16.to_le_bytes());
        v.extend_from_slice(&4u16.to_le_bytes());
        v.extend_from_slice(&0i32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&65535u32.to_le_bytes());
        v.extend_from_slice(&link_type.to_le_bytes());
        v.extend_from_slice(&ts_sec.to_le_bytes());
        v.extend_from_slice(&123_456u32.to_le_bytes());
        v.extend_from_slice(&(packet.len() as u32).to_le_bytes());
        v.extend_from_slice(&(packet.len() as u32).to_le_bytes());
        v.extend_from_slice(packet);
        v
    }

    fn pcap_be(link_type: u32, ts_sec: u32, packet: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&0xa1b2_c3d4u32.to_be_bytes());
        v.extend_from_slice(&2u16.to_be_bytes());
        v.extend_from_slice(&4u16.to_be_bytes());
        v.extend_from_slice(&0i32.to_be_bytes());
        v.extend_from_slice(&0u32.to_be_bytes());
        v.extend_from_slice(&65535u32.to_be_bytes());
        v.extend_from_slice(&link_type.to_be_bytes());
        v.extend_from_slice(&ts_sec.to_be_bytes());
        v.extend_from_slice(&123_456u32.to_be_bytes());
        v.extend_from_slice(&(packet.len() as u32).to_be_bytes());
        v.extend_from_slice(&(packet.len() as u32).to_be_bytes());
        v.extend_from_slice(packet);
        v
    }

    fn ethernet_ipv4_tcp() -> Vec<u8> {
        let mut p = vec![0u8; 14];
        p[12] = 0x08;
        p[13] = 0x00;
        let mut ip = vec![0u8; 20];
        ip[0] = 0x45;
        ip[2..4].copy_from_slice(&40u16.to_be_bytes());
        ip[8] = 64;
        ip[9] = 6;
        ip[12..16].copy_from_slice(&[10, 0, 0, 1]);
        ip[16..20].copy_from_slice(&[10, 0, 0, 2]);
        let mut tcp = vec![0u8; 20];
        tcp[0..2].copy_from_slice(&12345u16.to_be_bytes());
        tcp[2..4].copy_from_slice(&80u16.to_be_bytes());
        tcp[12] = 5 << 4;
        tcp[13] = 0x02; // SYN
        p.extend_from_slice(&ip);
        p.extend_from_slice(&tcp);
        p
    }

    #[test]
    fn parses_ethernet_ipv4_tcp() {
        let bytes = pcap_le(1, 1_700_000_000, &ethernet_ipv4_tcp());
        let mut parser = PcapParser::new();
        let out = parser.feed(&bytes);
        assert_eq!(out.len(), 1);
        let s = &out[0];
        assert!(s.contains("10.0.0.1:12345"), "{s}");
        assert!(s.contains("> 10.0.0.2:80"), "{s}");
        assert!(s.contains("TCP [SYN]"), "{s}");
        assert_eq!(parser.packet_count(), 1);
    }

    #[test]
    fn parses_big_endian_pcap() {
        let bytes = pcap_be(1, 1_700_000_000, &ethernet_ipv4_tcp());
        let mut parser = PcapParser::new();
        let out = parser.feed(&bytes);
        assert_eq!(out.len(), 1);
        assert!(out[0].contains("TCP [SYN]"), "{}", out[0]);
    }

    #[test]
    fn handles_records_split_across_chunks() {
        let bytes = pcap_le(1, 1, &ethernet_ipv4_tcp());
        let mut parser = PcapParser::new();
        let a = parser.feed(&bytes[..7]);
        let b = parser.feed(&bytes[7..]);
        assert!(a.is_empty());
        assert_eq!(b.len(), 1);
    }

    #[test]
    fn rejects_pcapng_with_warning() {
        let mut bytes = vec![0x0a, 0x0d, 0x0d, 0x0a];
        bytes.extend_from_slice(&[0u8; 20]);
        let mut parser = PcapParser::new();
        assert!(parser.feed(&bytes).is_empty());
        assert!(parser.take_warning().is_some());
    }

    #[test]
    fn unknown_magic_warns() {
        let bytes = [0u8; 24];
        let mut parser = PcapParser::new();
        assert!(parser.feed(&bytes).is_empty());
        assert!(parser.take_warning().is_some());
    }

    #[test]
    fn tcp_flags_format() {
        assert_eq!(tcp_flags(0x02), "SYN");
        assert_eq!(tcp_flags(0x12), "SYN,ACK");
        assert_eq!(tcp_flags(0), ".");
    }
}
