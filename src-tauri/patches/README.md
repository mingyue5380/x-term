# PATCHES

本仓库对第三方库的本地修补，全部归档在这里。

原则只有一条：**vendor 目录里的每一处改动都对应一个 `.patch`，按顺序应用后必须与目录逐字节一致**（校验命令见文末）。改 vendor 目录之前先读这份文件。

## russh 0.45.0

| | |
|---|---|
| 上游 | crates.io `russh 0.45.0`（`russh-0.45.0.crate` 的 sha256 以 `0a229f2a03daea3f` 开头） |
| 目录 | `src-tauri/vendor/russh` |
| 接入 | `src-tauri/Cargo.toml` 的 `[patch.crates-io] russh = { path = "vendor/russh" }` |
| 补丁 | `src-tauri/patches/russh/`，按文件名顺序应用；每份补丁开头有 `Subject` 和说明，`git apply`、`git am` 都能用 |
| 归档日期 | 2026-11-25 |

### 补丁一览

前 4 个是本地功能修补，后 4 个是安全公告的上游修复回移。

| # | 补丁 | 改了什么 | 对应上游 | 升级到 ≥ 0.63.1 之后 |
|---|---|---|---|---|
| 0001 | `keepalive-timer-reset-only-on-send` | keepalive 定时器只在发包后重置。原实现收到服务端数据也会重置，服务器持续有输出时客户端永不主动发包，JumpServer koko 约 30 秒踢掉空闲连接 | 无。上游在 0.51.0 改过又回退了 keepalive 行为（`a98e84c8`、`77bf308c`） | 先在 JumpServer 上实测，再决定去留 |
| 0002 | `channel-request-replies-use-recipient-channel` | 回 CHANNEL_SUCCESS / FAILURE 时用对端视角的 channel 号。原实现用客户端视角的号，x/crypto/ssh 服务端匹配不到就关闭整条连接 | #662（`6244a1c3`） | 删 |
| 0003 | `mlkem768x25519-kex` | 回移 `mlkem768x25519-sha256` 后量子混合密钥交换，排到默认表首位；新增 `ml-kem` 依赖 | 上游已原生支持（0.65.4 确认） | 删 |
| 0004 | `drop-unix-only-dev-deps` | 去掉仅 examples 使用、Windows 上编不过的 `termion`、`tokio-fd`，让 vendor 目录能在 Windows 上跑单测 | — | 随上游 |
| 0005 | `backport-RUSTSEC-2026-0493-decompressed-packet-limit` | 解压输出封顶 256 KiB + 1，超限报 `PacketSize`。原实现对解压后的大小没有上限 | `2692a6f6`（修复版本 0.61.1） | 删 |
| 0006 | `backport-RUSTSEC-2026-0492-ignore-unconfirmed-channel-messages` | 未确认 / 未知 channel 的 DATA、EOF、CLOSE、请求、窗口调整、成功失败一律忽略；`OPEN_FAILURE` 只要求 channel 存在 | `3430fd26`（修复版本 0.63.1） | 删 |
| 0007 | `backport-RUSTSEC-2026-0494-bounded-fields` | ① keyboard-interactive 的 `num-prompts` 先校验（不超过剩余字节数 / 5）再分配；② KEXINIT 的 8 个算法 name-list 超过 16 KiB 或 1024 项即拒绝 | `311f6cf1`、`72b250aa`（修复版本 0.61.0） | 删 |
| 0008 | `backport-GHSA-h5rc-j5f5-3gcm-window-adjust-overflow` | `CHANNEL_WINDOW_ADJUST` 的窗口累加改为饱和加法，不再回绕 | `0eb5e406`（修复版本 0.54.1） | 删 |

### 关于 0005–0008

- **0493 的主修复在应用层**：`src-tauri/src/ssh/client.rs` 把客户端的压缩算法表固定为 `none`（常量 `NO_COMPRESSION`），压缩路径从协商层面关死；0005 是纵深防御，保证即使压缩被重新打开也封顶。
- **0492 回移的是上游 2026-08-23 的版本**。上游 2026-11-21 又有两处后续加固没有回移：`0e033c01`（不接受非待确认 channel 的 `OPEN_CONFIRMATION` / `OPEN_FAILURE`）、`951bfb50`（对端 CLOSE 时丢弃排队数据）。随升级一并取得。
- **0494 的两部分对 0.45 意义不同**：`num-prompts` 是真实可达的（X-Term 的密码认证以 keyboard-interactive 先行，恶意服务端回一个 `u32::MAX` 就能让客户端尝试分配上百 GiB）；name-list 在 0.45 里是原地切分、不逐项分配，回移只是为了和上游边界一致。
- **0008 的公告不在 RustSec 库里**，所以 `cargo audit` 不会报它。
- **`cargo audit` 预计仍会报 0492 / 0493 / 0494**：它按 crate 名 + 版本号匹配，vendored 副本的版本号还是 0.45.0，不认本地回移。接入时在 `.cargo/audit.toml` 里对这三条写 `ignore`，理由指向本文件。（本机没装 cargo-audit，这一点未实测。）

### 验证

```sh
# vendor 自身：补丁 0003、0005–0008 带的单测，加上游自带的 client↔server 回环测试
cd src-tauri/vendor/russh && cargo test --lib --locked --offline

# 应用侧在场性：配置只通告 none、线上 KEXINIT 实测（只给 zlib 的服务端被拒绝）、解压封顶
cd src-tauri && cargo test --lib --offline ssh::client::tests
```

应用侧那组测试起了一个只做握手的假服务端。它必须用 tokio 的异步 `TcpListener::bind`：经 `std` 监听器 accept 出来的连接在 Windows 上是阻塞模式，无数据可读时会同步卡住单线程的测试运行时。

### 重放校验

在仓库根目录执行，`diff` 没有输出即补丁与目录一致。

```sh
R=$(mktemp -d)
tar -xzf "$HOME/.cargo/registry/cache/<registry>/russh-0.45.0.crate" -C "$R"
for p in src-tauri/patches/russh/*.patch; do
  git -C "$R/russh-0.45.0" -c core.autocrlf=false apply "$PWD/$p" || break
done
diff -rq --exclude=target --exclude=Cargo.lock "$R/russh-0.45.0" src-tauri/vendor/russh
```

### 新增或修改补丁

- **新增**：在 vendor 目录改好并通过验证后，确认工作区相对上次归档只有这一处改动，然后
  `git -c core.autocrlf=false diff --relative=src-tauri/vendor/russh -- src-tauri/vendor/russh > src-tauri/patches/russh/000N-<名字>.patch`
  （`--relative` 让补丁里的路径相对 crate 根）。文件名里写清缘由和对应的上游提交。
- **修改已有的补丁**：不要手改 `.patch`。重放到中间状态，在对应那一步之后修改，再重新生成该补丁及其后的补丁，最后跑重放校验。
- **`src-tauri/vendor/russh/Cargo.lock` 不在补丁范围内**（由 cargo 生成）。0003、0004 改了依赖，重新生成目录后用 `git checkout -- src-tauri/vendor/russh/Cargo.lock` 恢复。
- 行尾：补丁和 vendor 目录里的文件都是 LF，`git apply` 时带 `-c core.autocrlf=false`。
