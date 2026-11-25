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
use std::cell::RefCell;
use std::convert::TryInto;
use std::num::Wrapping;

use log::{debug, error, info, trace, warn};
// `remaining_len` 定义在 ssh-encoding 的 Reader 上（与 russh-keys 的 Reader 同名）。
use ssh_encoding::Reader as _;

use crate::client::{Handler, Msg, Prompt, Reply, Session};
use crate::key::PubKey;
use crate::keys::encoding::{Encoding, Reader};
use crate::keys::key::parse_public_key;
use crate::negotiation::{Named, Select};
use crate::parsing::{ChannelOpenConfirmation, ChannelType, OpenChannelMessage};
use crate::session::{Encrypted, EncryptedState, GlobalRequestResponse, Kex, KexInit};
use crate::{
    auth, msg, negotiation, strict_kex_violation, Channel, ChannelId, ChannelMsg,
    ChannelOpenFailure, ChannelParams, CryptoVec, Sig,
};

thread_local! {
    static SIGNATURE_BUFFER: RefCell<CryptoVec> = RefCell::new(CryptoVec::new());
}

impl Session {
    pub(crate) async fn client_read_encrypted<H: Handler>(
        &mut self,
        client: &mut H,
        seqn: &mut Wrapping<u32>,
        buf: &[u8],
    ) -> Result<(), H::Error> {
        #[allow(clippy::indexing_slicing)] // length checked
        {
            trace!(
                "client_read_encrypted, buf = {:?}",
                &buf[..buf.len().min(20)]
            );
        }
        // Either this packet is a KEXINIT, in which case we start a key re-exchange.
        if buf.first() == Some(&msg::KEXINIT) {
            debug!("Received KEXINIT");
            // Now, if we're encrypted:
            if let Some(ref mut enc) = self.common.encrypted {
                // If we're not currently re-keying, but buf is a rekey request
                let kexinit = if let Some(Kex::Init(kexinit)) = enc.rekey.take() {
                    Some(kexinit)
                } else if let Some(exchange) = enc.exchange.take() {
                    Some(KexInit::received_rekey(
                        exchange,
                        negotiation::Client::read_kex(
                            buf,
                            &self.common.config.as_ref().preferred,
                            None,
                        )?,
                        &enc.session_id,
                    ))
                } else {
                    None
                };

                if let Some(kexinit) = kexinit {
                    if let Some(ref algo) = kexinit.algo {
                        if self.common.strict_kex && !algo.strict_kex {
                            return Err(strict_kex_violation(msg::KEXINIT, 0).into());
                        }
                    }

                    let dhdone = kexinit.client_parse(
                        self.common.config.as_ref(),
                        &mut *self.common.cipher.local_to_remote,
                        buf,
                        &mut self.common.write_buffer,
                    )?;

                    if !enc.kex.skip_exchange() {
                        enc.rekey = Some(Kex::DhDone(dhdone));
                    }
                }
            } else {
                unreachable!()
            }
            self.flush()?;
            return Ok(());
        }

        if let Some(ref mut enc) = self.common.encrypted {
            match enc.rekey.take() {
                Some(Kex::DhDone(mut kexdhdone)) => {
                    return if kexdhdone.names.ignore_guessed {
                        kexdhdone.names.ignore_guessed = false;
                        enc.rekey = Some(Kex::DhDone(kexdhdone));
                        Ok(())
                    } else if buf.first() == Some(&msg::KEX_ECDH_REPLY) {
                        // We've sent ECDH_INIT, waiting for ECDH_REPLY
                        let kex = kexdhdone.server_key_check(true, client, buf).await?;
                        enc.rekey = Some(Kex::Keys(kex));
                        self.common
                            .cipher
                            .local_to_remote
                            .write(&[msg::NEWKEYS], &mut self.common.write_buffer);
                        self.flush()?;
                        self.common.maybe_reset_seqn();
                        Ok(())
                    } else {
                        error!("Wrong packet received");
                        Err(crate::Error::Inconsistent.into())
                    };
                }
                Some(Kex::Keys(newkeys)) => {
                    if buf.first() != Some(&msg::NEWKEYS) {
                        return Err(crate::Error::Kex.into());
                    }
                    self.common.write_buffer.bytes = 0;
                    enc.last_rekey = std::time::Instant::now();

                    // Ok, NEWKEYS received, now encrypted.
                    enc.flush_all_pending();
                    let mut pending = std::mem::take(&mut self.pending_reads);
                    for p in pending.drain(..) {
                        self.process_packet(client, &p).await?;
                    }
                    self.pending_reads = pending;
                    self.pending_len = 0;
                    self.common.newkeys(newkeys);
                    self.flush()?;

                    if self.common.strict_kex {
                        *seqn = Wrapping(0);
                    }

                    return Ok(());
                }
                Some(Kex::Init(k)) => {
                    enc.rekey = Some(Kex::Init(k));
                    self.pending_len += buf.len() as u32;
                    if self.pending_len > 2 * self.target_window_size {
                        return Err(crate::Error::Pending.into());
                    }
                    self.pending_reads.push(CryptoVec::from_slice(buf));
                    return Ok(());
                }
                rek => enc.rekey = rek,
            }
        }
        self.process_packet(client, buf).await
    }

    async fn process_packet<H: Handler>(
        &mut self,
        client: &mut H,
        buf: &[u8],
    ) -> Result<(), H::Error> {
        // If we've successfully read a packet.
        trace!("process_packet buf = {:?} bytes", buf.len());
        trace!("buf = {:?}", buf);
        let mut is_authenticated = false;
        if let Some(ref mut enc) = self.common.encrypted {
            match enc.state {
                EncryptedState::WaitingAuthServiceRequest {
                    ref mut accepted, ..
                } => {
                    debug!(
                        "waiting service request, {:?} {:?}",
                        buf.first(),
                        msg::SERVICE_ACCEPT
                    );
                    if buf.first() == Some(&msg::SERVICE_ACCEPT) {
                        let mut r = buf.reader(1);
                        if r.read_string().map_err(crate::Error::from)? == b"ssh-userauth" {
                            *accepted = true;
                            if let Some(ref meth) = self.common.auth_method {
                                let auth_request = match meth {
                                    crate::auth::Method::KeyboardInteractive { submethods } => {
                                        auth::AuthRequest {
                                            methods: auth::MethodSet::all(),
                                            partial_success: false,
                                            current: Some(
                                                auth::CurrentRequest::KeyboardInteractive {
                                                    submethods: submethods.to_string(),
                                                },
                                            ),
                                            rejection_count: 0,
                                        }
                                    }
                                    _ => auth::AuthRequest {
                                        methods: auth::MethodSet::all(),
                                        partial_success: false,
                                        current: None,
                                        rejection_count: 0,
                                    },
                                };
                                let len = enc.write.len();
                                #[allow(clippy::indexing_slicing)] // length checked
                                if enc.write_auth_request(&self.common.auth_user, meth) {
                                    debug!("enc: {:?}", &enc.write[len..]);
                                    enc.state = EncryptedState::WaitingAuthRequest(auth_request)
                                }
                            } else {
                                debug!("no auth method")
                            }
                        }
                    } else if buf.first() == Some(&msg::EXT_INFO) {
                        return self.handle_ext_info(client, buf);
                    } else {
                        debug!("unknown message: {:?}", buf);
                        return Err(crate::Error::Inconsistent.into());
                    }
                }
                EncryptedState::WaitingAuthRequest(ref mut auth_request) => {
                    if buf.first() == Some(&msg::USERAUTH_SUCCESS) {
                        debug!("userauth_success");
                        self.sender
                            .send(Reply::AuthSuccess)
                            .map_err(|_| crate::Error::SendError)?;
                        enc.state = EncryptedState::InitCompression;
                        enc.server_compression.init_decompress(&mut enc.decompress);
                        return Ok(());
                    } else if buf.first() == Some(&msg::USERAUTH_BANNER) {
                        let mut r = buf.reader(1);
                        let banner = r.read_string().map_err(crate::Error::from)?;
                        return if let Ok(banner) = std::str::from_utf8(banner) {
                            client.auth_banner(banner, self).await
                        } else {
                            Ok(())
                        };
                    } else if buf.first() == Some(&msg::USERAUTH_FAILURE) {
                        debug!("userauth_failure");

                        let mut r = buf.reader(1);
                        let remaining_methods = r.read_string().map_err(crate::Error::from)?;
                        debug!(
                            "remaining methods {:?}",
                            std::str::from_utf8(remaining_methods)
                        );
                        auth_request.methods = auth::MethodSet::empty();
                        for method in remaining_methods.split(|&c| c == b',') {
                            if let Some(m) = auth::MethodSet::from_bytes(method) {
                                auth_request.methods |= m
                            }
                        }
                        let no_more_methods = auth_request.methods.is_empty();
                        self.common.auth_method = None;
                        self.sender
                            .send(Reply::AuthFailure)
                            .map_err(|_| crate::Error::SendError)?;

                        // If no other authentication method is allowed by the server, give up.
                        if no_more_methods {
                            return Err(crate::Error::NoAuthMethod.into());
                        }
                    } else if buf.first() == Some(&msg::USERAUTH_INFO_REQUEST_OR_USERAUTH_PK_OK) {
                        if let Some(auth::CurrentRequest::PublicKey {
                            ref mut sent_pk_ok, ..
                        }) = auth_request.current
                        {
                            debug!("userauth_pk_ok");
                            *sent_pk_ok = true;
                        } else if let Some(auth::CurrentRequest::KeyboardInteractive { .. }) =
                            auth_request.current
                        {
                            debug!("keyboard_interactive");
                            let mut r = buf.reader(1);

                            // read fields
                            let name = String::from_utf8_lossy(
                                r.read_string().map_err(crate::Error::from)?,
                            )
                            .to_string();

                            let instructions = String::from_utf8_lossy(
                                r.read_string().map_err(crate::Error::from)?,
                            )
                            .to_string();

                            let _lang = r.read_string().map_err(crate::Error::from)?;
                            let n_prompts = r.read_u32().map_err(crate::Error::from)?;

                            // read prompts
                            // 回移 RUSTSEC-2026-0494（上游 311f6cf）：每个提示至少占
                            // 4 字节长度 + 1 字节回显标志，声明数量不可能超过「剩余
                            // 字节数 / 5」。原实现先按服务端给的 n_prompts 分配、再
                            // 逐个读取——回一个 u32::MAX 就能让客户端尝试分配上百 GiB
                            // （分配失败即 abort，整个进程退出）。
                            let max_prompts = r.remaining_len() / 5;
                            let n_prompts = n_prompts as usize;
                            if n_prompts > max_prompts {
                                return Err(crate::Error::Inconsistent.into());
                            }
                            let mut prompts = Vec::with_capacity(n_prompts);
                            for _i in 0..n_prompts {
                                let prompt = String::from_utf8_lossy(
                                    r.read_string().map_err(crate::Error::from)?,
                                );

                                let echo = r.read_byte().map_err(crate::Error::from)? != 0;
                                prompts.push(Prompt {
                                    prompt: prompt.to_string(),
                                    echo,
                                });
                            }

                            // send challenges to caller
                            self.sender
                                .send(Reply::AuthInfoRequest {
                                    name,
                                    instructions,
                                    prompts,
                                })
                                .map_err(|_| crate::Error::SendError)?;

                            // wait for response from handler
                            let responses = loop {
                                match self.receiver.recv().await {
                                    Some(Msg::AuthInfoResponse { responses }) => break responses,
                                    _ => {}
                                }
                            };
                            // write responses
                            enc.client_send_auth_response(&responses)?;
                            return Ok(());
                        }

                        // continue with userauth_pk_ok
                        match self.common.auth_method.take() {
                            Some(auth_method @ auth::Method::PublicKey { .. }) => {
                                self.common.buffer.clear();
                                enc.client_send_signature(
                                    &self.common.auth_user,
                                    &auth_method,
                                    &mut self.common.buffer,
                                )?
                            }
                            Some(auth_method @ auth::Method::OpenSSHCertificate { .. }) => {
                                self.common.buffer.clear();
                                enc.client_send_signature(
                                    &self.common.auth_user,
                                    &auth_method,
                                    &mut self.common.buffer,
                                )?
                            }
                            Some(auth::Method::FuturePublicKey { key }) => {
                                debug!("public key");
                                self.common.buffer.clear();
                                let i = enc.client_make_to_sign(
                                    &self.common.auth_user,
                                    &key,
                                    &mut self.common.buffer,
                                );
                                let len = self.common.buffer.len();
                                let buf =
                                    std::mem::replace(&mut self.common.buffer, CryptoVec::new());

                                self.sender
                                    .send(Reply::SignRequest { key, data: buf })
                                    .map_err(|_| crate::Error::SendError)?;
                                self.common.buffer = loop {
                                    match self.receiver.recv().await {
                                        Some(Msg::Signed { data }) => break data,
                                        _ => {}
                                    }
                                };
                                if self.common.buffer.len() != len {
                                    // The buffer was modified.
                                    push_packet!(enc.write, {
                                        #[allow(clippy::indexing_slicing)] // length checked
                                        enc.write.extend(&self.common.buffer[i..]);
                                    })
                                }
                            }
                            _ => {}
                        }
                    } else if buf.first() == Some(&msg::EXT_INFO) {
                        return self.handle_ext_info(client, buf);
                    } else {
                        debug!("unknown message: {:?}", buf);
                        return Err(crate::Error::Inconsistent.into());
                    }
                }
                EncryptedState::InitCompression => unreachable!(),
                EncryptedState::Authenticated => is_authenticated = true,
            }
        }
        if is_authenticated {
            self.client_read_authenticated(client, buf).await
        } else {
            Ok(())
        }
    }

    fn handle_ext_info<H: Handler>(&mut self, _client: &mut H, buf: &[u8]) -> Result<(), H::Error> {
        debug!("Received EXT_INFO: {:?}", buf);
        Ok(())
    }

    async fn client_read_authenticated<H: Handler>(
        &mut self,
        client: &mut H,
        buf: &[u8],
    ) -> Result<(), H::Error> {
        match buf.first() {
            Some(&msg::CHANNEL_OPEN_CONFIRMATION) => {
                debug!("channel_open_confirmation");
                let mut reader = buf.reader(1);
                let msg = ChannelOpenConfirmation::parse(&mut reader)?;
                let local_id = ChannelId(msg.recipient_channel);

                if let Some(ref mut enc) = self.common.encrypted {
                    if let Some(parameters) = enc.channels.get_mut(&local_id) {
                        parameters.confirm(&msg);
                    } else {
                        // We've not requested this channel, close connection.
                        return Err(crate::Error::Inconsistent.into());
                    }
                } else {
                    return Err(crate::Error::Inconsistent.into());
                };

                if let Some(channel) = self.channels.get(&local_id) {
                    channel
                        .send(ChannelMsg::Open {
                            id: local_id,
                            max_packet_size: msg.maximum_packet_size,
                            window_size: msg.initial_window_size,
                        })
                        .unwrap_or(());
                } else {
                    error!("no channel for id {local_id:?}");
                }

                client
                    .channel_open_confirmation(
                        local_id,
                        msg.maximum_packet_size,
                        msg.initial_window_size,
                        self,
                    )
                    .await
            }
            Some(&msg::CHANNEL_CLOSE) => {
                debug!("channel_close");
                let mut r = buf.reader(1);
                let channel_num = ChannelId(r.read_u32().map_err(crate::Error::from)?);
                // 回移 RUSTSEC-2026-0492（上游 3430fd2）：未确认的 channel 一律忽略，
                // 下同。否则恶意服务端可以凭任意 channel 号触发回调、伪造退出状态
                // 或提前关闭，把「下一个将被分配的 id」提前打上状态。
                if !self.common.is_established_channel(channel_num) {
                    return Ok(());
                }
                if let Some(ref mut enc) = self.common.encrypted {
                    // The CHANNEL_CLOSE message must be sent to the server at this point or the session
                    // will not be released.
                    enc.close(channel_num);
                }
                self.channels.remove(&channel_num);
                client.channel_close(channel_num, self).await
            }
            Some(&msg::CHANNEL_EOF) => {
                debug!("channel_eof");
                let mut r = buf.reader(1);
                let channel_num = ChannelId(r.read_u32().map_err(crate::Error::from)?);
                if !self.common.is_established_channel(channel_num) {
                    return Ok(());
                }
                if let Some(chan) = self.channels.get(&channel_num) {
                    let _ = chan.send(ChannelMsg::Eof);
                }
                client.channel_eof(channel_num, self).await
            }
            Some(&msg::CHANNEL_OPEN_FAILURE) => {
                debug!("channel_open_failure");
                let mut r = buf.reader(1);
                let channel_num = ChannelId(r.read_u32().map_err(crate::Error::from)?);
                let reason_code =
                    ChannelOpenFailure::from_u32(r.read_u32().map_err(crate::Error::from)?)
                        .unwrap_or(ChannelOpenFailure::Unknown);
                let descr = std::str::from_utf8(r.read_string().map_err(crate::Error::from)?)
                    .map_err(crate::Error::from)?;
                let language = std::str::from_utf8(r.read_string().map_err(crate::Error::from)?)
                    .map_err(crate::Error::from)?;
                // 回移 RUSTSEC-2026-0492（上游 3430fd2）：这条消息针对的是「本地已
                // 发起、尚未确认」的 channel，所以这里只要求它在加密态 channel
                // 表里存在，而不是要求 is_established_channel（后者要求已确认）。
                let known = match self.common.encrypted {
                    Some(ref mut enc) => enc.channels.remove(&channel_num).is_some(),
                    None => false,
                };
                if !known {
                    return Ok(());
                }

                if let Some(sender) = self.channels.remove(&channel_num) {
                    let _ = sender.send(ChannelMsg::OpenFailure(reason_code));
                }

                let _ = self.sender.send(Reply::ChannelOpenFailure);

                client
                    .channel_open_failure(channel_num, reason_code, descr, language, self)
                    .await
            }
            Some(&msg::CHANNEL_DATA) => {
                trace!("channel_data");
                let mut r = buf.reader(1);
                let channel_num = ChannelId(r.read_u32().map_err(crate::Error::from)?);
                let data = r.read_string().map_err(crate::Error::from)?;
                if !self.common.is_established_channel(channel_num) {
                    return Ok(());
                }
                let target = self.common.config.window_size;
                if let Some(ref mut enc) = self.common.encrypted {
                    if enc.adjust_window_size(channel_num, data, target) {
                        let next_window =
                            client.adjust_window(channel_num, self.target_window_size);
                        if next_window > 0 {
                            self.target_window_size = next_window
                        }
                    }
                }

                if let Some(chan) = self.channels.get(&channel_num) {
                    let _ = chan.send(ChannelMsg::Data {
                        data: CryptoVec::from_slice(data),
                    });
                }

                client.data(channel_num, data, self).await
            }
            Some(&msg::CHANNEL_EXTENDED_DATA) => {
                debug!("channel_extended_data");
                let mut r = buf.reader(1);
                let channel_num = ChannelId(r.read_u32().map_err(crate::Error::from)?);
                let extended_code = r.read_u32().map_err(crate::Error::from)?;
                let data = r.read_string().map_err(crate::Error::from)?;
                if !self.common.is_established_channel(channel_num) {
                    return Ok(());
                }
                let target = self.common.config.window_size;
                if let Some(ref mut enc) = self.common.encrypted {
                    if enc.adjust_window_size(channel_num, data, target) {
                        let next_window =
                            client.adjust_window(channel_num, self.target_window_size);
                        if next_window > 0 {
                            self.target_window_size = next_window
                        }
                    }
                }

                if let Some(chan) = self.channels.get(&channel_num) {
                    let _ = chan.send(ChannelMsg::ExtendedData {
                        ext: extended_code,
                        data: CryptoVec::from_slice(data),
                    });
                }

                client
                    .extended_data(channel_num, extended_code, data, self)
                    .await
            }
            Some(&msg::CHANNEL_REQUEST) => {
                let mut r = buf.reader(1);
                let channel_num = ChannelId(r.read_u32().map_err(crate::Error::from)?);
                let req = r.read_string().map_err(crate::Error::from)?;
                debug!(
                    "channel_request: {:?} {:?}",
                    channel_num,
                    std::str::from_utf8(req)
                );
                if !self.common.is_established_channel(channel_num) {
                    return Ok(());
                }
                match req {
                    b"xon-xoff" => {
                        r.read_byte().map_err(crate::Error::from)?; // should be 0.
                        let client_can_do = r.read_byte().map_err(crate::Error::from)? != 0;
                        if let Some(chan) = self.channels.get(&channel_num) {
                            let _ = chan.send(ChannelMsg::XonXoff { client_can_do });
                        }
                        client.xon_xoff(channel_num, client_can_do, self).await
                    }
                    b"exit-status" => {
                        r.read_byte().map_err(crate::Error::from)?; // should be 0.
                        let exit_status = r.read_u32().map_err(crate::Error::from)?;
                        if let Some(chan) = self.channels.get(&channel_num) {
                            let _ = chan.send(ChannelMsg::ExitStatus { exit_status });
                        }
                        client.exit_status(channel_num, exit_status, self).await
                    }
                    b"exit-signal" => {
                        r.read_byte().map_err(crate::Error::from)?; // should be 0.
                        let signal_name =
                            Sig::from_name(r.read_string().map_err(crate::Error::from)?)?;
                        let core_dumped = r.read_byte().map_err(crate::Error::from)? != 0;
                        let error_message =
                            std::str::from_utf8(r.read_string().map_err(crate::Error::from)?)
                                .map_err(crate::Error::from)?;
                        let lang_tag =
                            std::str::from_utf8(r.read_string().map_err(crate::Error::from)?)
                                .map_err(crate::Error::from)?;
                        if let Some(chan) = self.channels.get(&channel_num) {
                            let _ = chan.send(ChannelMsg::ExitSignal {
                                signal_name: signal_name.clone(),
                                core_dumped,
                                error_message: error_message.to_string(),
                                lang_tag: lang_tag.to_string(),
                            });
                        }
                        client
                            .exit_signal(
                                channel_num,
                                signal_name,
                                core_dumped,
                                error_message,
                                lang_tag,
                                self,
                            )
                            .await
                    }
                    b"keepalive@openssh.com" => {
                        let wants_reply = r.read_byte().map_err(crate::Error::from)?;
                        if wants_reply == 1 {
                            if let Some(ref mut enc) = self.common.encrypted {
                                // 回包必须用该 channel 的 recipient_channel
                                // （服务端视角的 id），而不是请求里的 channel_num
                                // （客户端视角的 id）。x/crypto/ssh 服务端收到
                                // CHANNEL_SUCCESS 时按 localId 查 channel，用客户端
                                // id 回包会匹配不到 → "invalid channel" 错误 →
                                // 整个连接被关闭（JumpServer koko 挂机 30 秒断线
                                // 的根因；russh 的 channel id 从 1 起分配，客户端
                                // id 与服务端 localId 通常不一致）。
                                let recipient = enc
                                    .channels
                                    .get(&channel_num)
                                    .map(|c| c.recipient_channel)
                                    .unwrap_or(channel_num.0);
                                self.common.wants_reply = false;
                                push_packet!(enc.write, {
                                    enc.write.push(msg::CHANNEL_SUCCESS);
                                    enc.write.push_u32_be(recipient);
                                });
                            }
                        } else {
                            warn!("Received keepalive without reply request!");
                        }
                        Ok(())
                    }
                    _ => {
                        let wants_reply = r.read_byte().map_err(crate::Error::from)?;
                        if wants_reply == 1 {
                            if let Some(ref mut enc) = self.common.encrypted {
                                // 与 keepalive 同理：CHANNEL_FAILURE 也必须回
                                // 服务端视角的 recipient_channel，否则服务端按
                                // localId 匹配不到响应而关闭连接。
                                let recipient = enc
                                    .channels
                                    .get(&channel_num)
                                    .map(|c| c.recipient_channel)
                                    .unwrap_or(channel_num.0);
                                self.common.wants_reply = false;
                                push_packet!(enc.write, {
                                    enc.write.push(msg::CHANNEL_FAILURE);
                                    enc.write.push_u32_be(recipient)
                                })
                            }
                        }
                        info!(
                            "Unknown channel request {:?} {:?}",
                            std::str::from_utf8(req),
                            wants_reply
                        );
                        Ok(())
                    }
                }
            }
            Some(&msg::CHANNEL_WINDOW_ADJUST) => {
                debug!("channel_window_adjust");
                let mut r = buf.reader(1);
                let channel_num = ChannelId(r.read_u32().map_err(crate::Error::from)?);
                let amount = r.read_u32().map_err(crate::Error::from)?;
                if !self.common.is_established_channel(channel_num) {
                    // 回移 RUSTSEC-2026-0492：未知 channel 的窗口调整直接丢弃。
                    // （原实现在这里返回 WrongChannel，恶意服务端可以用它断开
                    // 整条连接。）
                    return Ok(());
                }
                let mut new_size = 0;
                debug!("amount: {:?}", amount);
                if let Some(ref mut enc) = self.common.encrypted {
                    if let Some(ref mut channel) = enc.channels.get_mut(&channel_num) {
                        // 回移 GHSA-h5rc-j5f5-3gcm（上游 0eb5e406）：RFC 4254 §5.2
                        // 规定窗口不得超过 2^32 - 1；对端给一个大值即可让 u32 回绕
                        // （开溢出检查的构建直接 panic），改为饱和加法。
                        new_size = channel.recipient_window_size.saturating_add(amount);
                        channel.recipient_window_size = new_size;
                    }
                }

                if let Some(ref mut enc) = self.common.encrypted {
                    new_size -= enc.flush_pending(channel_num) as u32;
                }
                if let Some(chan) = self.channels.get(&channel_num) {
                    *chan.window_size().lock().await = new_size;

                    let _ = chan.send(ChannelMsg::WindowAdjusted { new_size });
                }
                client.window_adjusted(channel_num, new_size, self).await
            }
            Some(&msg::GLOBAL_REQUEST) => {
                let mut r = buf.reader(1);
                let req = r.read_string().map_err(crate::Error::from)?;
                let wants_reply = r.read_byte().map_err(crate::Error::from)?;
                if let Some(ref mut enc) = self.common.encrypted {
                    if req.starts_with(b"keepalive") {
                        if wants_reply == 1 {
                            trace!(
                                "Received keep alive message: {:?}",
                                std::str::from_utf8(req),
                            );
                            self.common.wants_reply = false;
                            push_packet!(enc.write, enc.write.push(msg::REQUEST_SUCCESS));
                        } else {
                            warn!("Received keepalive without reply request!");
                        }
                    } else if req == b"hostkeys-00@openssh.com" {
                        let mut keys = vec![];
                        loop {
                            match r.read_string() {
                                Ok(key) => {
                                    let key2 = <&[u8]>::clone(&key);
                                    let key =
                                        parse_public_key(key, None).map_err(crate::Error::from);
                                    match key {
                                        Ok(key) => keys.push(key),
                                        Err(err) => {
                                            debug!(
                                                "failed to parse announced host key {:?}: {:?}",
                                                key2, err
                                            )
                                        }
                                    }
                                }
                                Err(russh_keys::Error::IndexOutOfBounds) => break,
                                x => {
                                    x.map_err(crate::Error::from)?;
                                }
                            }
                        }
                        return client.openssh_ext_host_keys_announced(keys, self).await;
                    } else {
                        warn!(
                            "Unhandled global request: {:?} {:?}",
                            std::str::from_utf8(req),
                            wants_reply
                        );
                        self.common.wants_reply = false;
                        push_packet!(enc.write, enc.write.push(msg::REQUEST_FAILURE))
                    }
                }
                self.common.received_data = false;
                Ok(())
            }
            Some(&msg::CHANNEL_SUCCESS) => {
                let mut r = buf.reader(1);
                let channel_num = ChannelId(r.read_u32().map_err(crate::Error::from)?);
                if !self.common.is_established_channel(channel_num) {
                    return Ok(());
                }
                if let Some(chan) = self.channels.get(&channel_num) {
                    let _ = chan.send(ChannelMsg::Success);
                }
                client.channel_success(channel_num, self).await
            }
            Some(&msg::CHANNEL_FAILURE) => {
                let mut r = buf.reader(1);
                let channel_num = ChannelId(r.read_u32().map_err(crate::Error::from)?);
                if !self.common.is_established_channel(channel_num) {
                    return Ok(());
                }
                if let Some(chan) = self.channels.get(&channel_num) {
                    let _ = chan.send(ChannelMsg::Failure);
                }
                client.channel_failure(channel_num, self).await
            }
            Some(&msg::CHANNEL_OPEN) => {
                let mut r = buf.reader(1);
                let msg = OpenChannelMessage::parse(&mut r)?;

                if let Some(ref mut enc) = self.common.encrypted {
                    let id = enc.new_channel_id();
                    let channel = ChannelParams {
                        recipient_channel: msg.recipient_channel,
                        sender_channel: id,
                        recipient_window_size: msg.recipient_window_size,
                        sender_window_size: self.common.config.window_size,
                        recipient_maximum_packet_size: msg.recipient_maximum_packet_size,
                        sender_maximum_packet_size: self.common.config.maximum_packet_size,
                        confirmed: true,
                        wants_reply: false,
                        pending_data: std::collections::VecDeque::new(),
                        pending_eof: false,
                        pending_close: false,
                    };

                    let confirm = || {
                        debug!("confirming channel: {:?}", msg);
                        msg.confirm(
                            &mut enc.write,
                            id.0,
                            channel.sender_window_size,
                            channel.sender_maximum_packet_size,
                        );
                        enc.channels.insert(id, channel);
                    };

                    match &msg.typ {
                        ChannelType::Session => {
                            confirm();
                            client.server_channel_open_session(id, self).await?
                        }
                        ChannelType::DirectTcpip(d) => {
                            confirm();
                            client
                                .server_channel_open_direct_tcpip(
                                    id,
                                    &d.host_to_connect,
                                    d.port_to_connect,
                                    &d.originator_address,
                                    d.originator_port,
                                    self,
                                )
                                .await?
                        }
                        ChannelType::X11 {
                            originator_address,
                            originator_port,
                        } => {
                            confirm();
                            let channel = self.accept_server_initiated_channel(id, &msg);
                            client
                                .server_channel_open_x11(
                                    channel,
                                    originator_address,
                                    *originator_port,
                                    self,
                                )
                                .await?
                        }
                        ChannelType::ForwardedTcpIp(d) => {
                            confirm();
                            let channel = self.accept_server_initiated_channel(id, &msg);
                            client
                                .server_channel_open_forwarded_tcpip(
                                    channel,
                                    &d.host_to_connect,
                                    d.port_to_connect,
                                    &d.originator_address,
                                    d.originator_port,
                                    self,
                                )
                                .await?
                        }
                        ChannelType::AgentForward => {
                            confirm();
                            client.server_channel_open_agent_forward(id, self).await?
                        }
                        ChannelType::Unknown { typ } => {
                            if client.server_channel_handle_unknown(id, typ) {
                                confirm();
                            } else {
                                debug!("unknown channel type: {}", String::from_utf8_lossy(typ));
                                msg.unknown_type(&mut enc.write);
                            }
                        }
                    };
                    Ok(())
                } else {
                    Err(crate::Error::Inconsistent.into())
                }
            }
            Some(&msg::REQUEST_SUCCESS) => {
                trace!("Global Request Success");
                match self.open_global_requests.pop_front() {
                    Some(GlobalRequestResponse::Keepalive) => {
                        // ignore keepalives
                    }
                    Some(GlobalRequestResponse::TcpIpForward(return_channel)) => {
                        let result = if buf.len() == 1 {
                            // If a specific port was requested, the reply has no data
                            Some(0)
                        } else {
                            let mut r = buf.reader(1);
                            match r.read_u32() {
                                Ok(port) => Some(port),
                                Err(e) => {
                                    error!("Error parsing port for TcpIpForward request: {e:?}");
                                    None
                                }
                            }
                        };
                        let _ = return_channel.send(result);
                    }
                    Some(GlobalRequestResponse::CancelTcpIpForward(return_channel)) => {
                        let _ = return_channel.send(true);
                    }
                    None => {
                        error!("Received global request failure for unknown request!")
                    }
                }
                Ok(())
            }
            Some(&msg::REQUEST_FAILURE) => {
                trace!("global request failure");
                match self.open_global_requests.pop_front() {
                    Some(GlobalRequestResponse::Keepalive) => {
                        // ignore keepalives
                    }
                    Some(GlobalRequestResponse::TcpIpForward(return_channel)) => {
                        let _ = return_channel.send(None);
                    }
                    Some(GlobalRequestResponse::CancelTcpIpForward(return_channel)) => {
                        let _ = return_channel.send(false);
                    }
                    None => {
                        error!("Received global request failure for unknown request!")
                    }
                }
                Ok(())
            }
            m => {
                debug!("unknown message received: {:?}", m);
                Ok(())
            }
        }
    }

    fn accept_server_initiated_channel(
        &mut self,
        id: ChannelId,
        msg: &OpenChannelMessage,
    ) -> Channel<Msg> {
        let (channel, channel_ref) = Channel::new(
            id,
            self.inbound_channel_sender.clone(),
            msg.recipient_maximum_packet_size,
            msg.recipient_window_size,
        );

        self.channels.insert(id, channel_ref);

        channel
    }

    pub(crate) fn write_auth_request_if_needed(&mut self, user: &str, meth: auth::Method) -> bool {
        let mut is_waiting = false;
        if let Some(ref mut enc) = self.common.encrypted {
            is_waiting = match enc.state {
                EncryptedState::WaitingAuthRequest(_) => true,
                EncryptedState::WaitingAuthServiceRequest {
                    accepted,
                    ref mut sent,
                } => {
                    debug!("sending ssh-userauth service requset");
                    if !*sent {
                        let p = b"\x05\0\0\0\x0Cssh-userauth";
                        self.common
                            .cipher
                            .local_to_remote
                            .write(p, &mut self.common.write_buffer);
                        *sent = true
                    }
                    accepted
                }
                EncryptedState::InitCompression | EncryptedState::Authenticated => false,
            };
            debug!(
                "write_auth_request_if_needed: is_waiting = {:?}",
                is_waiting
            );
            if is_waiting {
                enc.write_auth_request(user, &meth);
            }
        }
        self.common.auth_user.clear();
        self.common.auth_user.push_str(user);
        self.common.auth_method = Some(meth);
        is_waiting
    }
}

impl Encrypted {
    fn write_auth_request(&mut self, user: &str, auth_method: &auth::Method) -> bool {
        // The server is waiting for our USERAUTH_REQUEST.
        push_packet!(self.write, {
            self.write.push(msg::USERAUTH_REQUEST);

            match *auth_method {
                auth::Method::None => {
                    self.write.extend_ssh_string(user.as_bytes());
                    self.write.extend_ssh_string(b"ssh-connection");
                    self.write.extend_ssh_string(b"none");
                    true
                }
                auth::Method::Password { ref password } => {
                    self.write.extend_ssh_string(user.as_bytes());
                    self.write.extend_ssh_string(b"ssh-connection");
                    self.write.extend_ssh_string(b"password");
                    self.write.push(0);
                    self.write.extend_ssh_string(password.as_bytes());
                    true
                }
                auth::Method::PublicKey { ref key } => {
                    self.write.extend_ssh_string(user.as_bytes());
                    self.write.extend_ssh_string(b"ssh-connection");
                    self.write.extend_ssh_string(b"publickey");
                    self.write.push(0); // This is a probe

                    debug!("write_auth_request: key - {:?}", key.name());
                    self.write.extend_ssh_string(key.name().as_bytes());
                    key.push_to(&mut self.write);
                    true
                }
                auth::Method::OpenSSHCertificate { ref cert, .. } => {
                    self.write.extend_ssh_string(user.as_bytes());
                    self.write.extend_ssh_string(b"ssh-connection");
                    self.write.extend_ssh_string(b"publickey");
                    self.write.push(0); // This is a probe

                    debug!("write_auth_request: cert - {:?}", cert.name());
                    self.write.extend_ssh_string(cert.name().as_bytes());
                    cert.push_to(&mut self.write);
                    true
                }
                auth::Method::FuturePublicKey { ref key, .. } => {
                    self.write.extend_ssh_string(user.as_bytes());
                    self.write.extend_ssh_string(b"ssh-connection");
                    self.write.extend_ssh_string(b"publickey");
                    self.write.push(0); // This is a probe

                    self.write.extend_ssh_string(key.name().as_bytes());
                    key.push_to(&mut self.write);
                    true
                }
                auth::Method::KeyboardInteractive { ref submethods } => {
                    debug!("Keyboard Iinteractive");
                    self.write.extend_ssh_string(user.as_bytes());
                    self.write.extend_ssh_string(b"ssh-connection");
                    self.write.extend_ssh_string(b"keyboard-interactive");
                    self.write.extend_ssh_string(b""); // lang tag is deprecated. Should be empty
                    self.write.extend_ssh_string(submethods.as_bytes());
                    true
                }
            }
        })
    }

    fn client_make_to_sign<Key: Named + PubKey>(
        &mut self,
        user: &str,
        key: &Key,
        buffer: &mut CryptoVec,
    ) -> usize {
        buffer.clear();
        buffer.extend_ssh_string(self.session_id.as_ref());

        let i0 = buffer.len();
        buffer.push(msg::USERAUTH_REQUEST);
        buffer.extend_ssh_string(user.as_bytes());
        buffer.extend_ssh_string(b"ssh-connection");
        buffer.extend_ssh_string(b"publickey");
        buffer.push(1);
        buffer.extend_ssh_string(key.name().as_bytes()); // TODO
        key.push_to(buffer);
        i0
    }

    fn client_send_signature(
        &mut self,
        user: &str,
        method: &auth::Method,
        buffer: &mut CryptoVec,
    ) -> Result<(), crate::Error> {
        match method {
            auth::Method::PublicKey { ref key, .. } => {
                let i0 = self.client_make_to_sign(user, key.as_ref(), buffer);
                // Extend with self-signature.
                key.add_self_signature(buffer)?;
                push_packet!(self.write, {
                    #[allow(clippy::indexing_slicing)] // length checked
                    self.write.extend(&buffer[i0..]);
                })
            }
            auth::Method::OpenSSHCertificate { ref key, ref cert } => {
                let i0 = self.client_make_to_sign(user, cert, buffer);
                // Extend with self-signature.
                key.add_self_signature(buffer)?;
                push_packet!(self.write, {
                    #[allow(clippy::indexing_slicing)] // length checked
                    self.write.extend(&buffer[i0..]);
                })
            }
            _ => {}
        }
        Ok(())
    }

    fn client_send_auth_response(&mut self, responses: &[String]) -> Result<(), crate::Error> {
        push_packet!(self.write, {
            self.write.push(msg::USERAUTH_INFO_RESPONSE);
            self.write
                .push_u32_be(responses.len().try_into().unwrap_or(0)); // number of responses

            for r in responses {
                self.write.extend_ssh_string(r.as_bytes()); // write the reponses
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use async_trait::async_trait;
    use tokio::sync::mpsc::{self, unbounded_channel, UnboundedReceiver};

    use super::*;
    use crate::channels::ChannelRef;
    use crate::cipher::{clear, CipherPair};
    use crate::client::Config;
    use crate::compression::{Compress, Compression, Decompress};
    use crate::kex::{KEXES, NONE};
    use crate::mac;
    use crate::session::{CommonSession, Exchange};
    use crate::sshbuffer::SSHBuffer;

    /// 构造一个已完成密钥交换的会话：`state` 决定它停在认证阶段还是已认证。
    fn new_session(
        state: EncryptedState,
        auth_method: Option<auth::Method>,
    ) -> (
        Session,
        UnboundedReceiver<Reply>,
        mpsc::Sender<Msg>,
    ) {
        let config = Arc::new(Config::default());
        let (msg_sender, msg_receiver) = mpsc::channel(16);
        let (reply_sender, reply_receiver) = unbounded_channel();
        let session = Session::new(
            config.window_size,
            CommonSession {
                write_buffer: SSHBuffer::new(),
                kex: None,
                auth_user: "user".to_owned(),
                auth_attempts: 0,
                auth_method,
                cipher: CipherPair {
                    local_to_remote: Box::new(clear::Key),
                    remote_to_local: Box::new(clear::Key),
                },
                encrypted: Some(Encrypted {
                    exchange: Some(Exchange::new()),
                    kex: KEXES.get(&NONE).unwrap().make(),
                    key: 0,
                    client_mac: mac::NONE,
                    server_mac: mac::NONE,
                    session_id: CryptoVec::new(),
                    state,
                    rekey: None,
                    channels: HashMap::new(),
                    last_channel_id: Wrapping(1),
                    write: CryptoVec::new(),
                    write_cursor: 0,
                    last_rekey: std::time::Instant::now(),
                    server_compression: Compression::None,
                    client_compression: Compression::None,
                    compress: Compress::None,
                    compress_buffer: CryptoVec::new(),
                    decompress: Decompress::None,
                }),
                config,
                wants_reply: false,
                disconnected: false,
                buffer: CryptoVec::new(),
                strict_kex: false,
                alive_timeouts: 0,
                received_data: false,
                remote_sshid: b"SSH-2.0-test".to_vec(),
            },
            msg_receiver,
            reply_sender,
        );
        (session, reply_receiver, msg_sender)
    }

    fn authenticated_session() -> Session {
        let (session, _replies, _msg_tx) =
            new_session(EncryptedState::Authenticated, None);
        session
    }

    /// 走真实代码路径发起一个 channel：CHANNEL_OPEN 已写入发送缓冲，
    /// 应用侧的流接收端返回给测试。
    fn open_pending(session: &mut Session) -> (ChannelId, UnboundedReceiver<ChannelMsg>) {
        let (sender, receiver) = unbounded_channel();
        let id = session.channel_open_session().unwrap();
        session.channels.insert(id, ChannelRef::new(sender));
        (id, receiver)
    }

    /// 只带 recipient channel 号的单字段消息（EOF / CLOSE / SUCCESS / FAILURE）。
    fn channel_msg(message: u8, channel: u32) -> Vec<u8> {
        let mut p = vec![message];
        p.extend_from_slice(&channel.to_be_bytes());
        p
    }

    fn ssh_string(buf: &mut Vec<u8>, s: &[u8]) {
        buf.extend_from_slice(&(s.len() as u32).to_be_bytes());
        buf.extend_from_slice(s);
    }

    /// `CHANNEL_REQUEST`：recipient、请求名、want_reply，随后是请求专属字段。
    fn channel_request(channel: u32, request: &str, want_reply: bool, rest: &[u8]) -> Vec<u8> {
        let mut p = vec![msg::CHANNEL_REQUEST];
        p.extend_from_slice(&channel.to_be_bytes());
        ssh_string(&mut p, request.as_bytes());
        p.push(u8::from(want_reply));
        p.extend_from_slice(rest);
        p
    }

    fn exit_status(channel: u32, status: u32) -> Vec<u8> {
        channel_request(channel, "exit-status", false, &status.to_be_bytes())
    }

    fn data(channel: u32, payload: &[u8]) -> Vec<u8> {
        let mut p = vec![msg::CHANNEL_DATA];
        p.extend_from_slice(&channel.to_be_bytes());
        ssh_string(&mut p, payload);
        p
    }

    fn window_adjust(channel: u32, amount: u32) -> Vec<u8> {
        let mut p = vec![msg::CHANNEL_WINDOW_ADJUST];
        p.extend_from_slice(&channel.to_be_bytes());
        p.extend_from_slice(&amount.to_be_bytes());
        p
    }

    fn open_confirmation(channel: u32, server_id: u32) -> Vec<u8> {
        let mut p = vec![msg::CHANNEL_OPEN_CONFIRMATION];
        p.extend_from_slice(&channel.to_be_bytes());
        p.extend_from_slice(&server_id.to_be_bytes());
        p.extend_from_slice(&1u32.to_be_bytes()); // initial window size
        p.extend_from_slice(&1u32.to_be_bytes()); // maximum packet size
        p
    }

    fn open_failure(channel: u32, reason: u32, description: &str) -> Vec<u8> {
        let mut p = vec![msg::CHANNEL_OPEN_FAILURE];
        p.extend_from_slice(&channel.to_be_bytes());
        p.extend_from_slice(&reason.to_be_bytes());
        ssh_string(&mut p, description.as_bytes());
        ssh_string(&mut p, b"en");
        p
    }

    /// 取出发送缓冲里的第一个报文负载，并把它移出缓冲。这里的发送缓冲是
    /// `push_packet!` 的输出：`u32 负载长度 + 负载`（填充到加密层才加）。
    fn next_packet_payload(write: &mut CryptoVec) -> Vec<u8> {
        let mut pending: Vec<u8> = std::mem::replace(write, CryptoVec::new()).to_vec();
        let packet_len = u32::from_be_bytes(pending[0..4].try_into().unwrap()) as usize;
        let payload = pending[4..4 + packet_len].to_vec();
        pending.drain(..4 + packet_len);
        write.extend(&pending);
        payload
    }

    /// 发送缓冲的当前长度，供「不得回包」断言做前后对比。
    fn queued_bytes(session: &Session) -> usize {
        session.common.encrypted.as_ref().unwrap().write.len()
    }

    /// 记录被触发的 channel 回调次数的 handler（X-Term 只覆写 check_server_key
    /// 与 server_channel_open_forwarded_tcpip，其余都是库默认的空实现）。
    #[derive(Debug, Default)]
    struct Probe {
        callbacks: Arc<AtomicUsize>,
    }

    impl Probe {
        fn hit(&mut self) -> Result<(), crate::Error> {
            self.callbacks.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[async_trait]
    impl Handler for Probe {
        type Error = crate::Error;

        async fn check_server_key(
            &mut self,
            _: &crate::keys::key::PublicKey,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
        async fn channel_open_confirmation(
            &mut self,
            _: ChannelId,
            _: u32,
            _: u32,
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            self.hit()
        }
        async fn channel_open_failure(
            &mut self,
            _: ChannelId,
            _: ChannelOpenFailure,
            _: &str,
            _: &str,
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            self.hit()
        }
        async fn channel_success(
            &mut self,
            _: ChannelId,
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            self.hit()
        }
        async fn channel_failure(
            &mut self,
            _: ChannelId,
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            self.hit()
        }
        async fn channel_close(&mut self, _: ChannelId, _: &mut Session) -> Result<(), Self::Error> {
            self.hit()
        }
        async fn channel_eof(&mut self, _: ChannelId, _: &mut Session) -> Result<(), Self::Error> {
            self.hit()
        }
        async fn data(&mut self, _: ChannelId, _: &[u8], _: &mut Session) -> Result<(), Self::Error> {
            self.hit()
        }
        async fn extended_data(
            &mut self,
            _: ChannelId,
            _: u32,
            _: &[u8],
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            self.hit()
        }
        async fn xon_xoff(
            &mut self,
            _: ChannelId,
            _: bool,
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            self.hit()
        }
        async fn exit_status(
            &mut self,
            _: ChannelId,
            _: u32,
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            self.hit()
        }
        async fn exit_signal(
            &mut self,
            _: ChannelId,
            _: Sig,
            _: bool,
            _: &str,
            _: &str,
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            self.hit()
        }
        async fn window_adjusted(
            &mut self,
            _: ChannelId,
            _: u32,
            _: &mut Session,
        ) -> Result<(), Self::Error> {
            self.hit()
        }
    }

    // ---- RUSTSEC-2026-0492：channel 限定消息只对「已打开」的 channel 生效 ----

    /// 恶意服务端在客户端发起 channel 之后、确认之前发来的各种「已打开」消息：
    /// 整体忽略——不投递到 channel 流、不触发回调、不动 channel 表、不回包。
    #[tokio::test]
    async fn messages_for_unconfirmed_channel_are_ignored() {
        let mut session = authenticated_session();
        let mut probe = Probe::default();
        let (id, mut stream) = open_pending(&mut session);
        let queued_before = queued_bytes(&session);

        let xon_xoff = channel_request(id.0, "xon-xoff", false, &[0, 1]);
        let keepalive = channel_request(id.0, "keepalive@openssh.com", true, &[]);
        let forged = [
            data(id.0, b"pwned"),
            window_adjust(id.0, 1),
            channel_request(id.0, "exit-signal", false, &[]),
            exit_status(id.0, 0),
            xon_xoff,
            keepalive,
            channel_msg(msg::CHANNEL_EOF, id.0),
            channel_msg(msg::CHANNEL_CLOSE, id.0),
            channel_msg(msg::CHANNEL_SUCCESS, id.0),
            channel_msg(msg::CHANNEL_FAILURE, id.0),
        ];
        for packet in &forged {
            session
                .client_read_authenticated(&mut probe, packet)
                .await
                .unwrap();
        }

        assert_eq!(probe.callbacks.load(Ordering::SeqCst), 0, "no callback may run");
        assert!(
            stream.try_recv().is_err(),
            "nothing may reach the channel stream"
        );
        assert!(!session.common.is_established_channel(id));
        assert_eq!(queued_bytes(&session), queued_before, "no reply may be queued");
    }

    /// 从未打开过的 channel 号同理；OPEN_FAILURE 也不处理（不发 Reply、不回调）。
    #[tokio::test]
    async fn messages_for_unknown_channel_are_ignored() {
        let (mut session, mut replies, _msg_tx) =
            new_session(EncryptedState::Authenticated, None);
        let mut probe = Probe::default();

        for packet in [
            window_adjust(4242, 1),
            exit_status(4242, 1),
            open_failure(4242, 2, "refused"),
            vec![msg::CHANNEL_CLOSE, 0, 0, 16, 144],
        ] {            session
                .client_read_authenticated(&mut probe, &packet)
                .await
                .unwrap();
        }

        assert_eq!(probe.callbacks.load(Ordering::SeqCst), 0);
        assert!(replies.try_recv().is_err(), "no Reply may be sent");
        assert!(session.common.encrypted.as_ref().unwrap().channels.is_empty());
    }

    /// 对照：确认之后的同类消息照常投递到 channel 流、照常触发回调。
    #[tokio::test]
    async fn messages_for_confirmed_channel_are_delivered() {
        let mut session = authenticated_session();
        let mut probe = Probe::default();
        let (id, mut stream) = open_pending(&mut session);

        session
            .client_read_authenticated(&mut probe, &open_confirmation(id.0, 100))
            .await
            .unwrap();
        assert!(session.common.is_established_channel(id));
        assert!(matches!(stream.recv().await, Some(ChannelMsg::Open { .. })));

        for packet in [
            data(id.0, b"hello"),
            exit_status(id.0, 3),
            window_adjust(id.0, 4096),
        ] {
            session
                .client_read_authenticated(&mut probe, &packet)
                .await
                .unwrap();
        }
        assert!(matches!(stream.recv().await, Some(ChannelMsg::Data { data }) if &data[..] == b"hello"));
        assert!(matches!(
            stream.recv().await,
            Some(ChannelMsg::ExitStatus { exit_status: 3 })
        ));
        assert!(matches!(stream.recv().await, Some(ChannelMsg::WindowAdjusted { .. })));
        assert_eq!(probe.callbacks.load(Ordering::SeqCst), 4);

        // 对端正常关闭：流被显式结束，channel 表清掉，回调一次。
        session
            .client_read_authenticated(&mut probe, &channel_msg(msg::CHANNEL_CLOSE, id.0))
            .await
            .unwrap();
        assert!(stream.recv().await.is_none());
        assert!(!session.common.is_established_channel(id));
        assert_eq!(probe.callbacks.load(Ordering::SeqCst), 5);
    }

    /// 对照：对「本地已发起、尚未确认」的 channel，OPEN_FAILURE 照常完成这次打开。
    #[tokio::test]
    async fn open_failure_completes_a_pending_open() {
        let mut session = authenticated_session();
        let mut probe = Probe::default();
        let (id, mut stream) = open_pending(&mut session);

        session
            .client_read_authenticated(&mut probe, &open_failure(id.0, 2, "refused"))
            .await
            .unwrap();

        assert!(matches!(stream.recv().await, Some(ChannelMsg::OpenFailure(_))));
        assert!(stream.recv().await.is_none());
        assert!(session.common.encrypted.as_ref().unwrap().channels.is_empty());
        assert!(session.channels.is_empty());
        assert_eq!(probe.callbacks.load(Ordering::SeqCst), 1);
    }

    /// 本地补丁 0002 的回归：校验加在 CHANNEL_REQUEST 分支入口，确认之后的
    /// keepalive 请求仍要回包，且回的是服务端视角的 channel 号。
    #[tokio::test]
    async fn keepalive_on_confirmed_channel_is_answered_with_recipient_id() {
        let mut session = authenticated_session();
        let mut probe = Probe::default();
        let (id, _stream) = open_pending(&mut session);
        session
            .client_read_authenticated(&mut probe, &open_confirmation(id.0, 100))
            .await
            .unwrap();
        let _ = next_packet_payload(&mut session.common.encrypted.as_mut().unwrap().write);

        session
            .client_read_authenticated(
                &mut probe,
                &channel_request(id.0, "keepalive@openssh.com", true, &[]),
            )
            .await
            .unwrap();

        let payload = next_packet_payload(&mut session.common.encrypted.as_mut().unwrap().write);
        assert_eq!(payload, vec![msg::CHANNEL_SUCCESS, 0, 0, 0, 100]);
    }

    // ---- RUSTSEC-2026-0494：字段先校验再分配 ----

    /// 处于「已发出 keyboard-interactive、等待服务器应答」状态的会话。
    fn keyboard_interactive_session() -> (
        Session,
        UnboundedReceiver<Reply>,
        mpsc::Sender<Msg>,
    ) {
        let auth_request = auth::AuthRequest {
            methods: auth::MethodSet::all(),
            partial_success: false,
            current: Some(auth::CurrentRequest::KeyboardInteractive {
                submethods: String::new(),
            }),
            rejection_count: 0,
        };
        new_session(
            EncryptedState::WaitingAuthRequest(auth_request),
            Some(auth::Method::KeyboardInteractive {
                submethods: String::new(),
            }),
        )
    }

    /// `USERAUTH_INFO_REQUEST`：name、instructions、language、num-prompts、提示列表。
    /// `declared_count` 可与实际提示数不一致，用来伪造声明数量。
    fn info_request(prompts: &[(&str, bool)], declared_count: Option<u32>) -> Vec<u8> {
        let mut p = vec![msg::USERAUTH_INFO_REQUEST_OR_USERAUTH_PK_OK];
        ssh_string(&mut p, b"name");
        ssh_string(&mut p, b"instructions");
        ssh_string(&mut p, b"");
        let count = declared_count.unwrap_or(prompts.len() as u32);
        p.extend_from_slice(&count.to_be_bytes());
        for (text, echo) in prompts {
            ssh_string(&mut p, text.as_bytes());
            p.push(u8::from(*echo));
        }
        p
    }

    /// 恶意服务端把 num-prompts 填成 u32::MAX：必须在分配之前被拒绝，
    /// 且不向应用发出任何 Reply。
    #[tokio::test]
    async fn oversized_keyboard_interactive_prompt_count_is_rejected() {
        let (mut session, mut replies, _msg_tx) = keyboard_interactive_session();
        let mut probe = Probe::default();

        for packet in [
            info_request(&[], Some(u32::MAX)),
            info_request(&[("Password: ", false)], Some(100)),
        ] {
            let err = session
                .client_read_encrypted(&mut probe, &mut Wrapping(0), &packet)
                .await
                .expect_err("declared prompt count exceeding the packet must fail");
            assert!(matches!(err, crate::Error::Inconsistent));
        }

        assert!(replies.try_recv().is_err(), "malformed packet must not emit a reply");
    }

    /// 对照：正常的键盘交互挑战照常转发给应用，应答照常写入发送缓冲。
    #[tokio::test]
    async fn keyboard_interactive_prompts_are_forwarded() {
        let (mut session, mut replies, msg_tx) = keyboard_interactive_session();
        let mut probe = Probe::default();
        msg_tx
            .send(Msg::AuthInfoResponse {
                responses: vec!["a".to_owned(), "b".to_owned()],
            })
            .await
            .unwrap();

        session
            .client_read_encrypted(
                &mut probe,
                &mut Wrapping(0),
                &info_request(&[("Password: ", false), ("OTP: ", true)], None),
            )
            .await
            .unwrap();

        let reply = replies.try_recv().expect("AuthInfoRequest must be forwarded");
        let (name, instructions, prompts) = match reply {
            Reply::AuthInfoRequest {
                name,
                instructions,
                prompts,
            } => (name, instructions, prompts),
            other => panic!("unexpected reply: {:?}", other),
        };
        assert_eq!((name.as_str(), instructions.as_str()), ("name", "instructions"));
        let seen: Vec<_> = prompts.iter().map(|p| (p.prompt.as_str(), p.echo)).collect();
        assert_eq!(seen, [("Password: ", false), ("OTP: ", true)]);

        let payload = next_packet_payload(&mut session.common.encrypted.as_mut().unwrap().write);
        assert_eq!(payload[0], msg::USERAUTH_INFO_RESPONSE);
    }

    // ---- GHSA-h5rc-j5f5-3gcm：窗口调整的 u32 溢出 ----

    /// 对端连续送出最大的窗口调整值：按 RFC 4254 §5.2 饱和到 2^32 - 1，不得溢出。
    #[tokio::test]
    async fn window_adjust_past_u32_saturates() {
        let mut session = authenticated_session();
        let mut probe = Probe::default();
        let (id, mut stream) = open_pending(&mut session);
        session
            .client_read_authenticated(&mut probe, &open_confirmation(id.0, 100))
            .await
            .unwrap();
        assert!(matches!(stream.recv().await, Some(ChannelMsg::Open { .. })));

        for _ in 0..2 {
            session
                .client_read_authenticated(&mut probe, &window_adjust(id.0, u32::MAX))
                .await
                .unwrap();
        }

        let window = session
            .common
            .encrypted
            .as_ref()
            .unwrap()
            .channels
            .get(&id)
            .unwrap()
            .recipient_window_size;
        assert_eq!(window, u32::MAX);
        for _ in 0..2 {
            assert!(matches!(
                stream.recv().await,
                Some(ChannelMsg::WindowAdjusted {
                    new_size: u32::MAX
                })
            ));
        }
    }
}
