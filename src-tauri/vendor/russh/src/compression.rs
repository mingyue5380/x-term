use std::convert::TryFrom;

#[cfg(feature = "flate2")]
use crate::cipher::MAXIMUM_DECOMPRESSED_PACKET_LEN;

#[derive(Debug, Clone)]
pub enum Compression {
    None,
    #[cfg(feature = "flate2")]
    Zlib,
}

#[derive(Debug)]
pub enum Compress {
    None,
    #[cfg(feature = "flate2")]
    Zlib(flate2::Compress),
}

#[derive(Debug)]
pub enum Decompress {
    None,
    #[cfg(feature = "flate2")]
    Zlib(flate2::Decompress),
}

#[derive(Debug, PartialEq, Eq, Copy, Clone, Hash)]
pub struct Name(&'static str);
impl AsRef<str> for Name {
    fn as_ref(&self) -> &str {
        self.0
    }
}

impl TryFrom<&str> for Name {
    type Error = ();
    fn try_from(s: &str) -> Result<Name, ()> {
        ALL_COMPRESSION_ALGORITHMS
            .iter()
            .find(|x| x.0 == s)
            .map(|x| **x)
            .ok_or(())
    }
}

pub const NONE: Name = Name("none");
#[cfg(feature = "flate2")]
pub const ZLIB: Name = Name("zlib");
#[cfg(feature = "flate2")]
pub const ZLIB_LEGACY: Name = Name("zlib@openssh.com");

pub const ALL_COMPRESSION_ALGORITHMS: &[&Name] = &[
    &NONE,
    #[cfg(feature = "flate2")]
    &ZLIB,
    #[cfg(feature = "flate2")]
    &ZLIB_LEGACY,
];

#[cfg(feature = "flate2")]
impl Compression {
    pub fn new(name: &Name) -> Self {
        if name == &ZLIB || name == &ZLIB_LEGACY {
            Compression::Zlib
        } else {
            Compression::None
        }
    }

    pub fn init_compress(&self, comp: &mut Compress) {
        if let Compression::Zlib = *self {
            if let Compress::Zlib(ref mut c) = *comp {
                c.reset()
            } else {
                *comp = Compress::Zlib(flate2::Compress::new(flate2::Compression::fast(), true))
            }
        } else {
            *comp = Compress::None
        }
    }

    pub fn init_decompress(&self, comp: &mut Decompress) {
        if let Compression::Zlib = *self {
            if let Decompress::Zlib(ref mut c) = *comp {
                c.reset(true)
            } else {
                *comp = Decompress::Zlib(flate2::Decompress::new(true))
            }
        } else {
            *comp = Decompress::None
        }
    }
}

#[cfg(not(feature = "flate2"))]
impl Compression {
    pub fn new(_name: &Name) -> Self {
        Compression::None
    }

    pub fn init_compress(&self, _: &mut Compress) {}

    pub fn init_decompress(&self, _: &mut Decompress) {}
}

#[cfg(not(feature = "flate2"))]
impl Compress {
    pub fn compress<'a>(
        &mut self,
        input: &'a [u8],
        _: &'a mut russh_cryptovec::CryptoVec,
    ) -> Result<&'a [u8], crate::Error> {
        Ok(input)
    }
}

#[cfg(not(feature = "flate2"))]
impl Decompress {
    pub fn decompress<'a>(
        &mut self,
        input: &'a [u8],
        _: &'a mut russh_cryptovec::CryptoVec,
    ) -> Result<&'a [u8], crate::Error> {
        Ok(input)
    }
}

#[cfg(feature = "flate2")]
impl Compress {
    pub fn compress<'a>(
        &mut self,
        input: &'a [u8],
        output: &'a mut russh_cryptovec::CryptoVec,
    ) -> Result<&'a [u8], crate::Error> {
        match *self {
            Compress::None => Ok(input),
            Compress::Zlib(ref mut z) => {
                output.clear();
                let n_in = z.total_in() as usize;
                let n_out = z.total_out() as usize;
                output.resize(input.len() + 10);
                let flush = flate2::FlushCompress::Partial;
                loop {
                    let n_in_ = z.total_in() as usize - n_in;
                    let n_out_ = z.total_out() as usize - n_out;
                    #[allow(clippy::indexing_slicing)] // length checked
                    let c = z.compress(&input[n_in_..], &mut output[n_out_..], flush)?;
                    match c {
                        flate2::Status::BufError => {
                            output.resize(output.len() * 2);
                        }
                        _ => break,
                    }
                }
                let n_out_ = z.total_out() as usize - n_out;
                #[allow(clippy::indexing_slicing)] // length checked
                Ok(&output[..n_out_])
            }
        }
    }
}

#[cfg(feature = "flate2")]
impl Decompress {
    pub fn decompress<'a>(
        &mut self,
        input: &'a [u8],
        output: &'a mut russh_cryptovec::CryptoVec,
    ) -> Result<&'a [u8], crate::Error> {
        match *self {
            Decompress::None => Ok(input),
            Decompress::Zlib(ref mut z) => {
                output.clear();
                let n_in = z.total_in() as usize;
                let n_out = z.total_out() as usize;
                // 回移 RUSTSEC-2026-0493（上游 2692a6f）：原实现对解压输出没有
                // 任何上限——线上一个很小的压缩包可以膨胀到数百 MiB 之后才被
                // 解析（仅大小检查覆盖的是压缩后的负载）。这里把输出缓冲封顶
                // 在「未压缩报文上限 + 1」，超限即以 PacketSize 拒绝。
                let max_output_len = MAXIMUM_DECOMPRESSED_PACKET_LEN
                    .checked_add(1)
                    .ok_or(crate::Error::PacketSize(usize::MAX))?;
                output.resize(input.len().clamp(1, max_output_len));
                let flush = flate2::FlushDecompress::None;
                loop {
                    let n_in_ = z.total_in() as usize - n_in;
                    let n_out_ = z.total_out() as usize - n_out;
                    #[allow(clippy::indexing_slicing)] // length checked
                    let d = z.decompress(&input[n_in_..], &mut output[n_out_..], flush);
                    let status = d?;
                    match status {
                        flate2::Status::Ok | flate2::Status::BufError => {
                            // 以下两个量描述「本次调用之前」的位置。
                            let consumed_all_input = n_in_ == input.len();
                            let output_full = n_out_ == output.len();

                            if !output_full && consumed_all_input {
                                break;
                            }

                            if !consumed_all_input && !output_full {
                                // 输入未耗尽、输出尚有余量：只可能是有进展的 Ok，
                                // 原地继续。相对上游多出的一处防御：若是 BufError
                                // （本次调用没有任何进展，flate2 契约下不该出现），
                                // 重试也不会有变化，显式报错以保证循环必然终止。
                                if status == flate2::Status::BufError {
                                    return Err(crate::Error::Inconsistent);
                                }
                                continue;
                            }

                            // 走到这里输出缓冲已满：按倍增长，封顶于 max + 1。
                            if output.len() == max_output_len {
                                break;
                            }
                            let next_len = output
                                .len()
                                .checked_mul(2)
                                .map(|len| len.min(max_output_len))
                                .ok_or(crate::Error::PacketSize(usize::MAX))?;
                            output.resize(next_len);
                        }
                        _ => break,
                    }
                }
                let n_out_ = z.total_out() as usize - n_out;
                if n_out_ > MAXIMUM_DECOMPRESSED_PACKET_LEN {
                    return Err(crate::Error::PacketSize(n_out_));
                }
                #[allow(clippy::indexing_slicing)] // length checked
                Ok(&output[..n_out_])
            }
        }
    }
}

#[cfg(all(test, feature = "flate2"))]
mod tests {
    use std::io::Write;

    use flate2::write::ZlibEncoder;

    use super::*;

    fn zlib(payload: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(payload).unwrap();
        encoder.finish().unwrap()
    }

    /// 用被测实现解一个 zlib 流，返回（解压结果, 输出缓冲的最终长度）。
    fn run(payload: &[u8]) -> (Result<Vec<u8>, crate::Error>, usize) {
        let mut decompressor = Decompress::Zlib(flate2::Decompress::new(true));
        let mut output = russh_cryptovec::CryptoVec::new();

        let result = decompressor
            .decompress(&zlib(payload), &mut output)
            .map(<[u8]>::to_vec);
        (result, output.len())
    }

    #[test]
    fn decompressed_packet_at_limit_is_accepted() {
        let payload = vec![b'A'; MAXIMUM_DECOMPRESSED_PACKET_LEN];
        let (result, _) = run(&payload);

        assert_eq!(result.unwrap().len(), MAXIMUM_DECOMPRESSED_PACKET_LEN);
    }

    #[test]
    fn oversized_decompressed_packet_is_rejected() {
        let payload = vec![b'A'; MAXIMUM_DECOMPRESSED_PACKET_LEN + 1024];
        let (result, _) = run(&payload);

        assert!(matches!(
            result,
            Err(crate::Error::PacketSize(len)) if len > MAXIMUM_DECOMPRESSED_PACKET_LEN
        ));
    }

    /// 线上约 64 KiB 的小包解出 64 MiB：必须被拒绝，且输出缓冲全程不超过上限。
    #[test]
    fn decompression_bomb_is_capped() {
        let payload = vec![0u8; 64 * 1024 * 1024];
        let (result, buffer_len) = run(&payload);

        assert!(matches!(
            result,
            Err(crate::Error::PacketSize(len)) if len > MAXIMUM_DECOMPRESSED_PACKET_LEN
        ));
        assert!(buffer_len <= MAXIMUM_DECOMPRESSED_PACKET_LEN + 1);
    }

    /// 正常但高压缩比的终端输出（满屏空白）：远小于上限，必须原样解出。
    #[test]
    fn highly_compressible_normal_packet_is_accepted() {
        let mut payload = vec![b' '; 200 * 1024];
        payload[0] = b'x';
        let (result, _) = run(&payload);

        assert_eq!(result.unwrap(), payload);
    }

    #[test]
    fn empty_compressed_packet_does_not_spin() {
        let mut decompressor = Decompress::Zlib(flate2::Decompress::new(true));
        let mut output = russh_cryptovec::CryptoVec::new();

        let decompressed = decompressor.decompress(&[], &mut output).unwrap();
        assert!(decompressed.is_empty());
    }

    /// 正常用法：SSH 的 `zlib` 模式是一条连续流，服务端每个报文后做一次
    /// Sync 刷新；客户端逐包调用。两个报文必须各自完整解出。
    #[test]
    fn successive_packets_on_one_stream_are_round_tripped() {
        use flate2::{Compress, FlushCompress, Status};

        let plaintexts = [b"first packet".as_slice(), b"second packet, a bit longer".as_slice()];
        let mut compressor = Compress::new(flate2::Compression::fast(), true);
        let mut wire = Vec::new();
        let mut packets = Vec::new();
        for &plain in &plaintexts {
            let start = wire.len();
            let mut chunk = [0u8; 512];
            loop {
                let (in_before, out_before) = (compressor.total_in(), compressor.total_out());
                let status = compressor
                    .compress(plain, &mut chunk, FlushCompress::Sync)
                    .unwrap();
                wire.extend_from_slice(&chunk[..(compressor.total_out() - out_before) as usize]);
                assert_ne!(status, Status::BufError, "compressor made no progress");
                if (compressor.total_in() - in_before) as usize == plain.len() {
                    break;
                }
            }
            packets.push(wire[start..].to_vec());
        }

        let mut decompressor = Decompress::Zlib(flate2::Decompress::new(true));
        let mut output = russh_cryptovec::CryptoVec::new();
        let mut got = Vec::new();
        for compressed in packets {
            let len = decompressor
                .decompress(&compressed, &mut output)
                .expect("legit packet must decompress")
                .len();
            got.extend_from_slice(&output[..len]);
        }

        assert_eq!(got, plaintexts.concat());
    }
}
