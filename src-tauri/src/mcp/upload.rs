//! 堡垒机会话文件传输（上传 / 下载）的**纯逻辑**部分（base64 分块 / 远端命令
//! 拼装 / 输出解析）。
//!
//! 为什么走 base64 而不是 SFTP：堡垒机模式下我们只有一条**进到目标主机的
//! 交互式 shell**（PTY）——绑定的 SSH 连接是堡垒机本身，不是资产主机，没有到
//! 目标主机的 SFTP 通道。所以把本地文件 base64 后分块 `printf` 追加到远端临时
//! 文件，最后 `base64 -d` 解码，并用字节数（尽力再加 sha256）校验结果。
//!
//! # 上传分块为什么这么小
//!
//! 交互式 shell 的终端输入队列（内核 N_TTY）只有 4096 字节。每一块必须以
//! **单行命令**写入，且整行长度必须 < 4096——否则当 shell 正忙于执行上一条命令
//! （此时不读 stdin）时，队列会溢出并**静默丢弃字符**。本模块的做法是：整行
//! 长度 = [`CHUNK_CHARS`] + 固定开销（约 60 字节），稳定小于 4096；并且调用方
//! 每块都等哨兵确认（意味着 shell 已回到提示符、重新开始读 stdin）才写下一条。
//! 两者结合，从构造上消除丢字符的可能。
//!
//! 代价是吞吐受往返延迟限制（每块约 2.2 KiB 原始数据），因此设了
//! [`MAX_UPLOAD_BYTES`] 上限；更大文件建议改用其它通道或拆包传输。
//!
//! # 下载分块为什么大得多
//!
//! 下载没有输入队列的限制，反过来受**输出**侧的约束：每块的输出必须整体留在
//! 会话的输出环形缓冲（256 KiB）内，否则缓冲头部被滚出、这一块就残缺了。
//! [`DOWNLOAD_CHUNK_BYTES`]（128 KiB）编码后约 175 KiB，留有余量；每块读到
//! 结束标记、校验长度后才取下一块。同样只有 shell 通道，上限同为 32 MiB。
//!
//! 本模块只放纯函数（便于单测）；PTY 读写编排见 `bastion::upload_file` /
//! `bastion::download_file`。

use std::path::Path;

use base64::Engine as _;
use sha2::{Digest, Sha256};

use crate::error::{AppError, AppResult};

/// 单块 base64 字符数。
///
/// 整行 = `printf '%s' '<本块>' >> '<临时文件>'`，长度约 [`CHUNK_CHARS`] + 60，
/// 必须小于终端输入队列的 4096 字节（见模块注释）。
pub const CHUNK_CHARS: usize = 3000;

/// 单个文件大小上限。
///
/// 受分块往返限制（每块约 2.2 KiB），上限取 32 MiB——按常见局域网/堡垒机往返
/// 估算仍在 15 分钟传输超时内；配置文件、脚本、几 MiB 的二进制都够用。
pub const MAX_UPLOAD_BYTES: u64 = 32 * 1024 * 1024;

/// 数值回显前缀（`wc -c` 的结果）。
///
/// 所有需要读回数值的命令都刻意把结果包成 `XTSIZE=<数字>`：哨兵回显里也会带上
/// 这段命令原文，若直接"取输出里的第一个数字"，在回显剥离失败时（长命令在
/// readline 里换行可能插入空格，此时 `clean_window` 会放弃剥离）可能把命令原文
/// 里的数字（如临时文件名 `.xterm-up-12345678.b64`）误当成结果。加前缀 + 取
/// **最后一次**出现，可保证读到的永远是命令的执行结果。
const SIZE_PREFIX: &str = "XTSIZE=";
/// 哈希回显前缀（`sha256sum` 的结果）。
const SHA_PREFIX: &str = "XTSHA=";

/// 上传前的准备结果（本地文件内容 + 远端命令所需信息）。
pub struct PreparedUpload {
    /// 文件字节数。
    pub size: u64,
    /// 本地文件 sha256（小写十六进制；远端无 sha256sum 时跳过比对）。
    pub sha256: String,
    /// 整份 base64 文本。
    pub b64: String,
    /// 远端临时文件路径（分块追加的目标，收尾时删除）。
    pub temp_path: String,
}

/// 读取并准备本地文件（base64 编码 + sha256 + 生成远端临时文件名）。
pub fn prepare(local_path: &Path) -> AppResult<PreparedUpload> {
    let meta = std::fs::metadata(local_path).map_err(|e| {
        AppError::InvalidInput(format!("读取本地文件失败 {}: {e}", local_path.display()))
    })?;
    if !meta.is_file() {
        return Err(AppError::InvalidInput(format!(
            "本地路径不是普通文件：{}",
            local_path.display()
        )));
    }
    let size = meta.len();
    if size > MAX_UPLOAD_BYTES {
        return Err(AppError::InvalidInput(format!(
            "文件过大（{} 字节）：经会话 shell 上传的上限为 {} MiB。请改用其它通道，或先在本地拆分后再传",
            size,
            MAX_UPLOAD_BYTES / 1024 / 1024
        )));
    }
    let bytes = std::fs::read(local_path)
        .map_err(|e| AppError::InvalidInput(format!("读取本地文件失败: {e}")))?;
    Ok(PreparedUpload {
        size,
        sha256: hex::encode(Sha256::digest(&bytes)),
        b64: base64::engine::general_purpose::STANDARD.encode(&bytes),
        temp_path: format!(
            "/tmp/.xterm-up-{}.b64",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ),
    })
}

/// 追加一块 base64 到远端临时文件（单行，长度受控）。
pub fn append_command(piece: &str, temp_path: &str) -> String {
    format!("printf '%s' '{piece}' >> {}", shell_quote(temp_path))
}

/// 校验远端临时文件的字节数（应等于 base64 文本长度）。
pub fn temp_size_command(temp_path: &str) -> String {
    format!(
        "echo \"{SIZE_PREFIX}$(wc -c < {})\"",
        shell_quote(temp_path)
    )
}

/// 解码临时文件到目标路径、删除临时文件，并回显目标文件字节数。
pub fn finalize_command(temp_path: &str, target_path: &str) -> String {
    let temp = shell_quote(temp_path);
    let target = shell_quote(target_path);
    format!(
        "base64 -d < {temp} > {target} && rm -f {temp} && echo \"{SIZE_PREFIX}$(wc -c < {target})\""
    )
}

/// 创建空目标文件并回显其字节数（本地文件为 0 字节时走这条，绕开 base64 链路）。
pub fn create_empty_command(target_path: &str) -> String {
    let target = shell_quote(target_path);
    format!(": > {target} && echo \"{SIZE_PREFIX}$(wc -c < {target})\"")
}

/// 尽力校验目标文件的 sha256（远端没有 sha256sum 时回显 `NOHASH`）。
pub fn sha256_command(target_path: &str) -> String {
    let target = shell_quote(target_path);
    format!(
        "command -v sha256sum >/dev/null 2>&1 && echo \"{SHA_PREFIX}$(sha256sum < {target})\" || echo NOHASH"
    )
}

/// 失败清理：删除远端临时文件（调用方忽略其结果）。
pub fn cleanup_command(temp_path: &str) -> String {
    format!("rm -f {}", shell_quote(temp_path))
}

/// POSIX 单引号转义（路径含空格 / 特殊字符时不破坏命令）。
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 解析命令回显的字节数（取**最后一次**出现的 `XTSIZE=` 之后紧跟的数字）。
///
/// 取最后一次：哨兵回显里也会出现命令原文（含 `XTSIZE=` 字样，后面跟的是
/// `$(wc -c …` 而非数字），真正结果总在其后。命中回显那处时解析出空串 → 返回
/// None → 调用方按"命令没执行/失败"处理，绝不会读到一个错误的数字。
///
/// 局限：路径本身含有 `XTSIZE=<数字>` 时，回显里的路径会被当成结果。上传的
/// 临时文件名由本模块生成，不会出现；下载的探测改用带随机前缀的
/// [`probe_command`] / [`parse_probe`]。
pub fn parse_size(out: &str) -> Option<u64> {
    number_after(out, SIZE_PREFIX)
}

/// `out` 中最后一次出现的 `prefix` 之后紧跟的数字（中间允许空白）。
fn number_after(out: &str, prefix: &str) -> Option<u64> {
    let idx = out.rfind(prefix)?;
    let rest = &out[idx + prefix.len()..];
    let digits: String = rest
        .chars()
        .skip_while(|c: &char| c.is_whitespace())
        .take_while(|c: &char| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// 解析 `sha256sum` 回显里的哈希（`XTSHA=` 之后首个 64 位十六进制 token）。
///
/// `NOHASH`（远端无 sha256sum）或未执行（回显里只有 `XTSHA=` 后跟 `$(...)`）
/// 都返回 None。
pub fn parse_sha256(out: &str) -> Option<String> {
    let idx = out.rfind(SHA_PREFIX)?;
    let rest = &out[idx + SHA_PREFIX.len()..];
    rest.split_whitespace()
        .find(|t| t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
}

// ===========================================================================
// 下载
// ===========================================================================

/// 下载时每块原始数据的字节数（128 KiB）。
///
/// 每块的输出（base64 约 4/3 倍，加换行约 178 KiB）必须整体留在会话的输出环形
/// 缓冲（256 KiB）内——超过的话缓冲头部被滚出，这一块就残缺了（见模块注释）。
pub const DOWNLOAD_CHUNK_BYTES: u64 = 128 * 1024;

/// 下载的单文件大小上限（与上传一致）。
pub const MAX_DOWNLOAD_BYTES: u64 = MAX_UPLOAD_BYTES;

/// 下载块的起止标记行。
///
/// 标记由 `printf '\nXTDL_%s\n' BEGIN` 生成：命令回显里出现的是 `XTDL_%s`，
/// 永远拼不出一行完整的标记——即使回显没被剥离，也不会把它误当成数据。
const BEGIN_LINE: &str = "XTDL_BEGIN";
const END_LINE: &str = "XTDL_END";

/// 探测远端文件：是普通文件且可读时回显其字节数（`XTSZ<nonce>=`）。
///
/// 前缀带每次调用随机生成的 `nonce`：解析时只认这个前缀，路径里就算恰好含有
/// 类似的字样也不会被当成结果（命令回显里的路径出现在真正结果之前）。
pub fn probe_command(remote_path: &str, nonce: &str) -> String {
    let p = shell_quote(remote_path);
    format!("[ -f {p} ] && [ -r {p} ] && echo \"XTSZ{nonce}=$(wc -c < {p})\"")
}

/// 解析探测结果：独占一行的 `XTSZ<nonce>=<字节数>`（取最后一次出现）。
///
/// 要求整行恰好是「前缀 + 数字」：命令回显里 `echo` 后面还有路径等内容，哪怕
/// 折行后有一段以同样的字样开头，也不会整行正好是前缀加数字，不会被误读。
pub fn parse_probe(out: &str, nonce: &str) -> Option<u64> {
    let prefix = format!("XTSZ{nonce}=");
    out.lines()
        .filter_map(|line| {
            line.strip_prefix(prefix.as_str())?
                .trim()
                .parse::<u64>()
                .ok()
        })
        .next_back()
}

/// 尽力校验远端文件**开头 `size` 字节**的 sha256（远端没有 sha256sum 时回显 `NOHASH`）。
///
/// 下载按探测时的大小分段读取。文件在传输期间被追加（正在写的日志）时，整份
/// 文件的哈希和本地拿到的那一段对不上，校验必然失败、重试也一样——所以只比对
/// 读到的这一段。
pub fn sha256_range_command(remote_path: &str, size: u64) -> String {
    let target = shell_quote(remote_path);
    format!(
        "command -v sha256sum >/dev/null 2>&1 && echo \"{SHA_PREFIX}$(head -c {size} < {target} | sha256sum)\" || echo NOHASH"
    )
}

/// 打印第 `index` 块（从 0 计）的 base64，前后各一行标记。
///
/// 用 `tail -c +N | head -c LEN` 取块而不是 `dd`：`dd` 遇到短读会就此止步
/// （`iflag=fullblock` 不是哪里都有），`head` 则一直读到够数或文件尾。`--` 之后
/// 才是文件名：以 `-` 开头的相对路径不会被当成选项。
pub fn chunk_command(remote_path: &str, index: u64) -> String {
    let p = shell_quote(remote_path);
    let offset = index * DOWNLOAD_CHUNK_BYTES + 1;
    format!(
        "printf '\\nXTDL_%s\\n' BEGIN; tail -c +{offset} -- {p} | head -c {DOWNLOAD_CHUNK_BYTES} | base64; \
         printf '\\nXTDL_%s\\n' END"
    )
}

/// `raw_len` 字节经 base64 编码后的字符数（含填充）。
pub fn expected_b64_len(raw_len: usize) -> usize {
    raw_len.div_ceil(3) * 4
}

/// 从一步命令的输出里取出两行标记之间的 base64（去掉换行）。
///
/// 输出结构：`[命令回显（可能折行）] [空行] XTDL_BEGIN [base64 行…] [空行]
/// XTDL_END …`。只认**独占一行**的标记，且要先见到起始标记、再见到结束标记；
/// 中间的空行忽略（标记前的换行与 base64 末尾的换行各产生一个）。
pub fn parse_chunk(window: &str) -> Result<String, String> {
    let lines: Vec<&str> = window.lines().map(str::trim).collect();
    let begin = lines
        .iter()
        .position(|l| *l == BEGIN_LINE)
        .ok_or("输出里没有起始标记（命令可能未执行）")?;
    let end = lines[begin + 1..]
        .iter()
        .position(|l| *l == END_LINE)
        .map(|i| begin + 1 + i)
        .ok_or("输出里没有结束标记（数据未传完）")?;
    Ok(lines[begin + 1..end].concat())
}

/// 解码一块：必须是规范的 base64，且解出的字节数与期望值完全相等。
///
/// 字节数逐块核对：`head -c` 短读、输出被截都会在这里暴露，不会被当成
/// "最后一块本来就比较短"。
pub fn decode_chunk(b64: &str, expect_raw: usize) -> Result<Vec<u8>, String> {
    let data = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| format!("不是规范的 base64：{e}"))?;
    if data.len() != expect_raw {
        return Err(format!("解出 {} 字节，期望 {}", data.len(), expect_raw));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_line_stays_within_tty_buffer() {
        // 最坏情况：整行长度（含哨兵后缀）必须小于终端输入队列的 4096 字节，
        // 否则 shell 忙于执行上一条命令时会丢字符。
        let piece = "A".repeat(CHUNK_CHARS);
        let line = append_command(&piece, "/tmp/.xterm-up-12345678.b64");
        // 哨兵后缀 `; echo __XTERM_BASTION_<16 位十六进制>__` 约 41 字节。
        let full = line.len() + 41;
        assert!(full < 4096, "整行 {full} 字节，超过终端输入队列上限");
        assert!(full < 3900, "整行 {full} 字节，余量不足");
    }

    #[test]
    fn commands_quote_paths() {
        assert_eq!(
            append_command("QUJD", "/tmp/a.b64"),
            "printf '%s' 'QUJD' >> '/tmp/a.b64'"
        );
        assert_eq!(
            finalize_command("/tmp/a.b64", "/opt/my app/x.bin"),
            "base64 -d < '/tmp/a.b64' > '/opt/my app/x.bin' && rm -f '/tmp/a.b64' \
             && echo \"XTSIZE=$(wc -c < '/opt/my app/x.bin')\""
        );
        // 路径里的单引号按 POSIX 规则转义（终止-转义-续接），命令不被截断。
        assert_eq!(shell_quote("/a'b"), "'/a'\\''b'");
        assert_eq!(
            create_empty_command("/tmp/x"),
            ": > '/tmp/x' && echo \"XTSIZE=$(wc -c < '/tmp/x')\""
        );
    }

    #[test]
    fn parses_prefixed_size_not_echoed_digits() {
        // 正常情况：只有命令输出。
        assert_eq!(parse_size("XTSIZE=12345\n"), Some(12345));
        assert_eq!(parse_size("XTSIZE=0"), Some(0));

        // 回显未被剥离（长命令在 readline 里换行时可能发生）时必须取执行结果，
        // 而不是命令原文里的数字——这里临名文件名刻意全为数字，复现该场景。
        let with_echo = "echo \"XTSIZE=$(wc -c < '/tmp/.xterm-up-12345678.b64')\"\r\n\
                         XTSIZE=4096\r\nroot@web01:~# ";
        assert_eq!(parse_size(with_echo), Some(4096));

        // 命令未执行（只有回显、没有结果）→ None，而不是误读文件名里的 12345678。
        let echo_only = "echo \"XTSIZE=$(wc -c < '/tmp/.xterm-up-12345678.b64')\"\r\nroot@web01:~# ";
        assert_eq!(parse_size(echo_only), None);

        assert_eq!(parse_size("no prefix here 123"), None);
        assert_eq!(parse_size(""), None);
    }

    #[test]
    fn parses_prefixed_sha256() {
        let hash = "a".repeat(64);
        assert_eq!(parse_sha256(&format!("XTSHA={hash}  -\n")), Some(hash.clone()));
        // 回显 + 结果：取结果。
        assert_eq!(
            parse_sha256(&format!(
                "echo \"XTSHA=$(sha256sum < '/x')\"\r\nXTSHA={hash}  -\r\n"
            )),
            Some(hash.clone())
        );
        // 远端没有 sha256sum → NOHASH → None（跳过哈希校验，只信字节数）。
        assert_eq!(parse_sha256("NOHASH\n"), None);
        assert_eq!(parse_sha256(""), None);
        // 长度对但不是十六进制 → 不认。
        assert_eq!(parse_sha256(&format!("XTSHA={}", "z".repeat(64))), None);
    }

    /// 一步下载命令的完整输出：回显 + 标记 + base64 + 哨兵 + 提示符。
    fn download_window(echo: &str, body: &str) -> String {
        format!(
            "{echo}\r\n\r\nXTDL_BEGIN\r\n{body}\r\n\r\nXTDL_END\r\n\
             __XTERM_BASTION_1a2b3c4d5e6f__\r\nroot@web01:~# "
        )
    }

    /// 下载的远端命令：路径加引号，块偏移随序号递增，大小受 `head -c` 约束。
    #[test]
    fn download_commands_address_chunks() {
        assert_eq!(
            probe_command("/var/log/a b.log", "ab12cd34"),
            "[ -f '/var/log/a b.log' ] && [ -r '/var/log/a b.log' ] \
             && echo \"XTSZab12cd34=$(wc -c < '/var/log/a b.log')\""
        );
        let first = chunk_command("/var/log/app.log", 0);
        assert!(first.starts_with("printf '\\nXTDL_%s\\n' BEGIN; "));
        assert!(first.contains("tail -c +1 -- '/var/log/app.log' | head -c 131072 | base64"));
        assert!(first.ends_with("printf '\\nXTDL_%s\\n' END"));
        // 第 3 块从 3 × 131072 + 1 字节处开始（tail -c 的偏移从 1 计）。
        assert!(chunk_command("/var/log/app.log", 3).contains("tail -c +393217 "));
        // 以 - 开头的相对路径：`--` 之后才是文件名，不会被当成选项。
        assert!(chunk_command("-x.log", 0).contains("tail -c +1 -- '-x.log' "));
    }

    /// 探测结果只认本次的前缀：路径里恰好含有 `XTSIZE=数字` 之类的字样、以及
    /// 命令回显，都不会被当成结果。
    #[test]
    fn download_probe_ignores_echo_and_path_lookalikes() {
        let nonce = "7f3a9c";
        let cmd = probe_command("/tmp/XTSZ7f3a9c=0", nonce);
        // 只有回显（文件不存在 / 不可读）：命令后面的部分不会执行 → None。
        assert_eq!(
            parse_probe(&format!("{cmd}\r\nbash: test: 0\r\nroot@web01:~# "), nonce),
            None
        );
        // 回显 + 结果：取结果。
        assert_eq!(
            parse_probe(&format!("{cmd}\r\nXTSZ{nonce}=12345\r\n"), nonce),
            Some(12345)
        );
        // 别的调用的前缀不算。
        assert_eq!(parse_probe("XTSZdeadbeef=999", nonce), None);
        // 路径里的字样在回显里出现、且没有结果时：None（而不是误读成 0）。
        let echoed = probe_command("/tmp/XTSZ7f3a9c=0", nonce) + "\r\n";
        assert_eq!(parse_probe(&echoed, nonce), None);
    }

    /// 下载后的哈希校验只算读到的开头一段：正在被追加的日志也能通过。
    #[test]
    fn download_hash_covers_only_the_probed_range() {
        let cmd = sha256_range_command("/var/log/app.log", 131072);
        assert!(cmd.contains("head -c 131072 < '/var/log/app.log' | sha256sum"));
        assert!(cmd.ends_with("|| echo NOHASH"));
    }

    /// 一块的输出必须整体落在会话的输出环形缓冲内，否则缓冲头部被滚出。
    #[test]
    fn download_chunk_fits_in_output_ring() {
        let b64 = expected_b64_len(DOWNLOAD_CHUNK_BYTES as usize);
        // base64 每 76 列折一行，PTY 再把每个换行变成 CRLF。
        let wrapped = b64 + (b64 / 76 + 1) * 2;
        let cap = crate::ssh::session::OUTPUT_BUFFER_CAP;
        // 留 32 KiB 给回显、标记、哨兵、提示符。
        assert!(
            wrapped + 32 * 1024 < cap,
            "一块输出 {wrapped} 字节，缓冲余量不足"
        );
    }

    /// 下载：从输出里取出标记之间的 base64，换行（PTY 的 CRLF、base64 自身的
    /// 折行）被去掉。
    #[test]
    fn parses_download_chunk() {
        // "hello world" 的 base64，模拟 10 列折行。
        let b64 = "aGVsbG8gd29ybGQ=";
        let folded = format!("{}\r\n{}", &b64[..10], &b64[10..]);
        let window = download_window(
            "$ printf '\\nXTDL_%s\\n' BEGIN; tail -c +1 '/tmp/a' | head -c 131072 | base64; \
             printf '\\nXTDL_%s\\n' END; echo __XTERM_BASTION_1a2b3c4d5e6f__",
            &folded,
        );
        assert_eq!(parse_chunk(&window).unwrap(), b64);
        assert_eq!(decode_chunk(b64, 11).unwrap(), b"hello world");

        // 回显没被剥离、还带空格折行时同样能取对：标记在回显里永远不独占一行。
        let wrapped_echo = download_window(
            "$ printf '\\nXTDL_%s\\n' BEGIN; tail -c +1 '/tmp/a' | head -c 131072 | ba   \r\n\
             se64; printf '\\nXTDL_%s\\n' END; echo __XTERM_BASTION_1a2b3c4d5e6f__",
            &folded,
        );
        assert_eq!(parse_chunk(&wrapped_echo).unwrap(), b64);
    }

    /// 下载：标记不全（命令没执行 / 数据没传完）时报错，而不是取到半块数据。
    #[test]
    fn rejects_incomplete_download_chunk() {
        let echo_only = "$ printf '\\nXTDL_%s\\n' BEGIN; tail -c +1 '/tmp/a' | base64; \
                         printf '\\nXTDL_%s\\n' END; echo __XTERM_BASTION_1a2b3c4d5e6f__\r\n\
                         bash: tail: command not found\r\nroot@web01:~# ";
        assert!(parse_chunk(echo_only).unwrap_err().contains("起始标记"));
        assert!(
            parse_chunk("XTDL_BEGIN\r\naGVs\r\n")
                .unwrap_err()
                .contains("结束标记")
        );
    }

    /// 下载：必须是规范 base64，且解出的字节数与期望的原始字节数相等。
    #[test]
    fn download_chunk_must_match_expected_size() {
        assert_eq!(expected_b64_len(0), 0);
        assert_eq!(expected_b64_len(1), 4);
        assert_eq!(expected_b64_len(3), 4);
        assert_eq!(expected_b64_len(4), 8);
        assert_eq!(expected_b64_len(DOWNLOAD_CHUNK_BYTES as usize) % 4, 0);

        // 比期望短（远端短读 / 输出被截）：不能当成"这块本来就这么短"。
        assert!(decode_chunk("aGVsbG8=", 6).unwrap_err().contains("字节"));
        // 标记之间混进了别的内容（不是 base64）。
        assert!(
            decode_chunk("aGVsbG8g**", 9)
                .unwrap_err()
                .contains("规范的 base64")
        );
        // 一块的上限是 DOWNLOAD_CHUNK_BYTES：超出即报错。
        let too_long = "A".repeat(expected_b64_len(DOWNLOAD_CHUNK_BYTES as usize + 1));
        assert!(decode_chunk(&too_long, DOWNLOAD_CHUNK_BYTES as usize).is_err());
    }
}
