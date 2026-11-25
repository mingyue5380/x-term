use std::borrow::Cow;
// Copyright 2016 Pierre-Étienne Meunier
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
use std::str::from_utf8;

use log::debug;
use rand::RngCore;

use crate::cipher::CIPHERS;
use crate::kex::{EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT, EXTENSION_OPENSSH_STRICT_KEX_AS_SERVER};
use crate::keys::encoding::{Encoding, Position, Reader};
use crate::keys::key;
use crate::keys::key::{KeyPair, PublicKey};
use crate::server::Config;
use crate::{cipher, compression, kex, mac, msg, CryptoVec, Error};

#[derive(Debug, Clone)]
pub struct Names {
    pub kex: kex::Name,
    pub key: key::Name,
    pub cipher: cipher::Name,
    pub client_mac: mac::Name,
    pub server_mac: mac::Name,
    pub server_compression: compression::Compression,
    pub client_compression: compression::Compression,
    pub ignore_guessed: bool,
    pub strict_kex: bool,
}

/// Lists of preferred algorithms. This is normally hard-coded into implementations.
#[derive(Debug, Clone)]
pub struct Preferred {
    /// Preferred key exchange algorithms.
    pub kex: Cow<'static, [kex::Name]>,
    /// Preferred host & public key algorithms.
    pub key: Cow<'static, [key::Name]>,
    /// Preferred symmetric ciphers.
    pub cipher: Cow<'static, [cipher::Name]>,
    /// Preferred MAC algorithms.
    pub mac: Cow<'static, [mac::Name]>,
    /// Preferred compression algorithms.
    pub compression: Cow<'static, [compression::Name]>,
}

impl Preferred {
    pub(crate) fn possible_host_key_algos_for_keys(
        &self,
        available_host_keys: &[KeyPair],
    ) -> Vec<key::Name> {
        self.key
            .iter()
            .filter(|n| available_host_keys.iter().any(|k| k.name() == n.0))
            .copied()
            .collect::<Vec<_>>()
    }
}

const SAFE_KEX_ORDER: &[kex::Name] = &[
    kex::MLKEM768_X25519,
    kex::CURVE25519,
    kex::CURVE25519_PRE_RFC_8731,
    kex::DH_G16_SHA512,
    kex::DH_G14_SHA256,
    kex::EXTENSION_SUPPORT_AS_CLIENT,
    kex::EXTENSION_SUPPORT_AS_SERVER,
    kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
    kex::EXTENSION_OPENSSH_STRICT_KEX_AS_SERVER,
];

const CIPHER_ORDER: &[cipher::Name] = &[
    cipher::CHACHA20_POLY1305,
    cipher::AES_256_GCM,
    cipher::AES_256_CTR,
    cipher::AES_192_CTR,
    cipher::AES_128_CTR,
];

const HMAC_ORDER: &[mac::Name] = &[
    mac::HMAC_SHA512_ETM,
    mac::HMAC_SHA256_ETM,
    mac::HMAC_SHA512,
    mac::HMAC_SHA256,
    mac::HMAC_SHA1_ETM,
    mac::HMAC_SHA1,
];

const COMPRESSION_ORDER: &[compression::Name] = &[
    compression::NONE,
    #[cfg(feature = "flate2")]
    compression::ZLIB,
    #[cfg(feature = "flate2")]
    compression::ZLIB_LEGACY,
];

impl Preferred {
    pub const DEFAULT: Preferred = Preferred {
        kex: Cow::Borrowed(SAFE_KEX_ORDER),
        key: Cow::Borrowed(&[
            key::ED25519,
            key::ECDSA_SHA2_NISTP256,
            key::ECDSA_SHA2_NISTP521,
            key::RSA_SHA2_256,
            key::RSA_SHA2_512,
        ]),
        cipher: Cow::Borrowed(CIPHER_ORDER),
        mac: Cow::Borrowed(HMAC_ORDER),
        compression: Cow::Borrowed(COMPRESSION_ORDER),
    };

    pub const COMPRESSED: Preferred = Preferred {
        kex: Cow::Borrowed(SAFE_KEX_ORDER),
        key: Preferred::DEFAULT.key,
        cipher: Cow::Borrowed(CIPHER_ORDER),
        mac: Cow::Borrowed(HMAC_ORDER),
        compression: Cow::Borrowed(COMPRESSION_ORDER),
    };
}

impl Default for Preferred {
    fn default() -> Preferred {
        Preferred::DEFAULT
    }
}

/// Named algorithms.
pub trait Named {
    /// The name of this algorithm.
    fn name(&self) -> &'static str;
}

impl Named for () {
    fn name(&self) -> &'static str {
        ""
    }
}

use crate::keys::key::ED25519;

impl Named for PublicKey {
    fn name(&self) -> &'static str {
        match self {
            PublicKey::Ed25519(_) => ED25519.0,
            PublicKey::RSA { ref hash, .. } => hash.name().0,
            PublicKey::EC { ref key } => key.algorithm(),
        }
    }
}

impl Named for KeyPair {
    fn name(&self) -> &'static str {
        match self {
            KeyPair::Ed25519 { .. } => ED25519.0,
            KeyPair::RSA { ref hash, .. } => hash.name().0,
            KeyPair::EC { ref key } => key.algorithm(),
        }
    }
}

/// name-list 的字节上限（RUSTSEC-2026-0494）。
const MAX_NAME_LIST_BYTES: usize = 16 * 1024;
/// name-list 的条目上限（RUSTSEC-2026-0494）。
const MAX_NAME_LIST_ENTRIES: usize = 1024;

pub(crate) trait Select {
    fn is_server() -> bool;

    fn select<S: AsRef<str> + Clone>(a: &[S], b: &[u8]) -> Option<(bool, S)>;

    /// 读取一个算法 name-list，先校验再交给 [`Select::select`] 解析。
    ///
    /// 回移 RUSTSEC-2026-0494（上游 72b250aa）：name-list 超过 16 KiB 或 1024 项
    /// 即拒绝。0.45 的 `select` 是原地按逗号切分、不逐项分配，不存在上游修复的
    /// 那种放大；这里沿用同一上限，使 vendored 副本的边界解码与上游一致。
    fn read_name_list<'a>(r: &mut Position<'a>) -> Result<&'a [u8], Error> {
        let list = r.read_string()?;
        if list.len() > MAX_NAME_LIST_BYTES {
            return Err(Error::Inconsistent);
        }
        if list.split(|&b| b == b',').nth(MAX_NAME_LIST_ENTRIES).is_some() {
            return Err(Error::Inconsistent);
        }
        Ok(list)
    }

    /// `available_host_keys`, if present, is used to limit the host key algorithms to the ones we have keys for.
    fn read_kex(
        buffer: &[u8],
        pref: &Preferred,
        available_host_keys: Option<&[KeyPair]>,
    ) -> Result<Names, Error> {
        let mut r = buffer.reader(17);

        // Key exchange

        let kex_string = Self::read_name_list(&mut r)?;
        let (kex_both_first, kex_algorithm) = Self::select(&pref.kex, kex_string).ok_or_else(||
        {
            debug!(
                "Could not find common kex algorithm, other side only supports {:?}, we only support {:?}",
                from_utf8(kex_string),
                pref.kex
            );
            Error::NoCommonKexAlgo
        })?;

        // Strict kex detection

        let strict_kex_requested = pref.kex.contains(if Self::is_server() {
            &EXTENSION_OPENSSH_STRICT_KEX_AS_SERVER
        } else {
            &EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT
        });
        let strict_kex_provided = Self::select(
            &[if Self::is_server() {
                EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT
            } else {
                EXTENSION_OPENSSH_STRICT_KEX_AS_SERVER
            }],
            kex_string,
        )
        .is_some();
        if strict_kex_requested && strict_kex_provided {
            debug!("strict kex enabled")
        }

        // Host key

        let key_string: &[u8] = Self::read_name_list(&mut r)?;
        let possible_host_key_algos = match available_host_keys {
            Some(available_host_keys) => pref.possible_host_key_algos_for_keys(available_host_keys),
            None => pref.key.iter().map(ToOwned::to_owned).collect::<Vec<_>>(),
        };

        let (key_both_first, key_algorithm) =
            Self::select(&possible_host_key_algos[..], key_string).ok_or_else(|| {
                debug!(
                    "Could not find common key algorithm, other side only supports {:?}, we only support {:?}",
                    from_utf8(key_string),
                    pref.key
                );
                Error::NoCommonKeyAlgo
            })?;

        // Cipher

        let cipher_string = Self::read_name_list(&mut r)?;
        let (_cipher_both_first, cipher) =
            Self::select(&pref.cipher, cipher_string).ok_or_else(|| {
                debug!(
                "Could not find common cipher, other side only supports {:?}, we only support {:?}",
                from_utf8(cipher_string),
                pref.cipher
            );
                Error::NoCommonCipher
            })?;
        Self::read_name_list(&mut r)?; // cipher server-to-client.
        debug!("kex {}", line!());

        // MAC

        let need_mac = CIPHERS.get(&cipher).map(|x| x.needs_mac()).unwrap_or(false);

        let client_mac = if let Some((_, m)) = Self::select(&pref.mac, Self::read_name_list(&mut r)?) {
            m
        } else if need_mac {
            return Err(Error::NoCommonMac);
        } else {
            mac::NONE
        };
        let server_mac = if let Some((_, m)) = Self::select(&pref.mac, Self::read_name_list(&mut r)?) {
            m
        } else if need_mac {
            return Err(Error::NoCommonMac);
        } else {
            mac::NONE
        };

        // Compression

        debug!("kex {}", line!());
        // client-to-server compression.
        let client_compression =
            if let Some((_, c)) = Self::select(&pref.compression, Self::read_name_list(&mut r)?) {
                compression::Compression::new(&c)
            } else {
                return Err(Error::NoCommonCompression);
            };
        debug!("kex {}", line!());
        // server-to-client compression.
        let server_compression =
            if let Some((_, c)) = Self::select(&pref.compression, Self::read_name_list(&mut r)?) {
                compression::Compression::new(&c)
            } else {
                return Err(Error::NoCommonCompression);
            };
        debug!("client_compression = {:?}", client_compression);
        r.read_string()?; // languages client-to-server
        r.read_string()?; // languages server-to-client

        let follows = r.read_byte()? != 0;
        Ok(Names {
            kex: kex_algorithm,
            key: key_algorithm,
            cipher,
            client_mac,
            server_mac,
            client_compression,
            server_compression,
            // Ignore the next packet if (1) it follows and (2) it's not the correct guess.
            ignore_guessed: follows && !(kex_both_first && key_both_first),
            strict_kex: strict_kex_requested && strict_kex_provided,
        })
    }
}

pub struct Server;
pub struct Client;

impl Select for Server {
    fn is_server() -> bool {
        true
    }

    fn select<S: AsRef<str> + Clone>(server_list: &[S], client_list: &[u8]) -> Option<(bool, S)> {
        let mut both_first_choice = true;
        for c in client_list.split(|&x| x == b',') {
            for s in server_list {
                if c == s.as_ref().as_bytes() {
                    return Some((both_first_choice, s.clone()));
                }
                both_first_choice = false
            }
        }
        None
    }
}

impl Select for Client {
    fn is_server() -> bool {
        false
    }

    fn select<S: AsRef<str> + Clone>(client_list: &[S], server_list: &[u8]) -> Option<(bool, S)> {
        let mut both_first_choice = true;
        for c in client_list {
            for s in server_list.split(|&x| x == b',') {
                if s == c.as_ref().as_bytes() {
                    return Some((both_first_choice, c.clone()));
                }
                both_first_choice = false
            }
        }
        None
    }
}

pub fn write_kex(
    prefs: &Preferred,
    buf: &mut CryptoVec,
    server_config: Option<&Config>,
) -> Result<(), Error> {
    // buf.clear();
    buf.push(msg::KEXINIT);

    let mut cookie = [0; 16];
    rand::thread_rng().fill_bytes(&mut cookie);

    buf.extend(&cookie); // cookie
    buf.extend_list(prefs.kex.iter().filter(|k| {
        !(if server_config.is_some() {
            [
                crate::kex::EXTENSION_SUPPORT_AS_CLIENT,
                crate::kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
            ]
        } else {
            [
                crate::kex::EXTENSION_SUPPORT_AS_SERVER,
                crate::kex::EXTENSION_OPENSSH_STRICT_KEX_AS_SERVER,
            ]
        })
        .contains(*k)
    })); // kex algo

    if let Some(server_config) = server_config {
        // Only advertise host key algorithms that we have keys for.
        buf.extend_list(
            prefs
                .key
                .iter()
                .filter(|name| server_config.keys.iter().any(|k| k.name() == name.0)),
        );
    } else {
        buf.extend_list(prefs.key.iter());
    }

    buf.extend_list(prefs.cipher.iter()); // cipher client to server
    buf.extend_list(prefs.cipher.iter()); // cipher server to client

    buf.extend_list(prefs.mac.iter()); // mac client to server
    buf.extend_list(prefs.mac.iter()); // mac server to client
    buf.extend_list(prefs.compression.iter()); // compress client to server
    buf.extend_list(prefs.compression.iter()); // compress server to client

    buf.write_empty_list(); // languages client to server
    buf.write_empty_list(); // languagesserver to client

    buf.push(0); // doesn't follow
    buf.extend(&[0, 0, 0, 0]); // reserved
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一份 KEXINIT 负载：消息号 + cookie + 8 个算法 name-list + 语言等尾部字段。
    /// `lists` 依次是 kex、host key、cipher×2、mac×2、compression×2。
    fn kexinit(lists: [&[u8]; 8]) -> CryptoVec {
        let mut buf = CryptoVec::new();
        buf.push(msg::KEXINIT);
        buf.extend(&[0u8; 16]);
        for list in lists {
            buf.extend_ssh_string(list);
        }
        buf.extend_ssh_string(b""); // languages client-to-server
        buf.extend_ssh_string(b""); // languages server-to-client
        buf.push(0); // first_kex_packet_follows
        buf.extend(&[0, 0, 0, 0]); // reserved
        buf
    }

    /// 每个字段都能协商通过的基准 KEXINIT。
    fn baseline() -> [&'static [u8]; 8] {
        [
            b"curve25519-sha256",
            b"ssh-ed25519",
            b"aes128-ctr",
            b"aes128-ctr",
            b"hmac-sha2-256",
            b"hmac-sha2-256",
            b"none",
            b"none",
        ]
    }

    fn read(buf: &CryptoVec) -> Result<Names, Error> {
        Client::read_kex(buf, &Preferred::default(), None)
    }

    #[test]
    fn well_formed_kexinit_is_negotiated() {
        let names = read(&kexinit(baseline())).unwrap();

        assert_eq!(names.kex, kex::CURVE25519);
        assert_eq!(names.key, key::ED25519);
        assert!(matches!(
            names.client_compression,
            compression::Compression::None
        ));
    }

    /// 客户端自己写出的 KEXINIT 必须能被同一份偏好表读回。
    #[test]
    fn write_kex_output_round_trips_through_read_kex() {
        let pref = Preferred::default();
        let mut buf = CryptoVec::new();
        write_kex(&pref, &mut buf, None).unwrap();

        let names = Client::read_kex(&buf, &pref, None).unwrap();
        assert_eq!(names.kex, pref.kex[0]);
        assert_eq!(names.key, pref.key[0]);
        assert_eq!(names.cipher, pref.cipher[0]);
        assert_eq!(names.client_mac, pref.mac[0]);
    }

    /// RUSTSEC-2026-0494：name-list 恰好 16 KiB 时通过边界检查（之后因无公共
    /// 算法而协商失败），多 1 个字节即被拒绝。
    #[test]
    fn oversized_name_list_is_rejected() {
        let at_limit = vec![b'a'; MAX_NAME_LIST_BYTES];
        let mut lists: [&[u8]; 8] = baseline();
        lists[0] = &at_limit;
        assert!(matches!(read(&kexinit(lists)), Err(Error::NoCommonKexAlgo)));

        let over = vec![b'a'; MAX_NAME_LIST_BYTES + 1];
        let mut lists: [&[u8]; 8] = baseline();
        lists[0] = &over;
        assert!(matches!(read(&kexinit(lists)), Err(Error::Inconsistent)));
    }

    /// RUSTSEC-2026-0494：1024 项在限内，1025 项被拒绝（两个列表都远小于 16 KiB）。
    #[test]
    fn name_list_with_too_many_entries_is_rejected() {
        let joined = |entries: usize| vec![b"a".as_slice(); entries].join(&b',');
        let at_limit = joined(MAX_NAME_LIST_ENTRIES);
        let mut lists: [&[u8]; 8] = baseline();
        lists[0] = &at_limit;
        assert!(matches!(read(&kexinit(lists)), Err(Error::NoCommonKexAlgo)));

        let over = joined(MAX_NAME_LIST_ENTRIES + 1);
        let mut lists: [&[u8]; 8] = baseline();
        lists[0] = &over;
        assert!(matches!(read(&kexinit(lists)), Err(Error::Inconsistent)));
    }

    /// 8 个算法 name-list 字段逐个换成超长列表，每一个都必须被拦下。
    #[test]
    fn every_name_list_field_is_bounded() {
        let over = vec![b'a'; MAX_NAME_LIST_BYTES + 1];
        for field in 0..8 {
            let mut lists: [&[u8]; 8] = baseline();
            lists[field] = &over;
            assert!(
                matches!(read(&kexinit(lists)), Err(Error::Inconsistent)),
                "field {} was not bounded",
                field
            );
        }
    }

    /// 服务端一侧共用同一个 name-list 读取函数（X-Term 不用服务端，仅作对照）。
    #[test]
    fn server_side_reader_applies_the_same_bound() {
        let over = vec![b'a'; MAX_NAME_LIST_BYTES + 1];
        let mut lists: [&[u8]; 8] = baseline();
        lists[0] = &over;

        let err = Server::read_kex(&kexinit(lists), &Preferred::default(), None).unwrap_err();
        assert!(matches!(err, Error::Inconsistent));
    }
}
