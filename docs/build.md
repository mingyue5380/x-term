# 构建与发布指南

X-Term 的构建、发布与开发辅助脚本说明（脚本**全部为 Python 3.7+，已不再使用 bat**）。

> `scripts/` 目录整体被 git 忽略、不入库（里面还有签名私钥等本地文件），所以这份说明放在 `docs/` 下随仓库维护，是构建文档的唯一正式版本。

| 脚本 | 用途 | 常用度 |
|---|---|---|
| `build-update.py` | ⭐ **发布构建**：版本号 +1 → 构建 NSIS 安装包 → 生成 `update.json` | 发布时用 |
| `build.py` | release 构建（版本号不变，不生成 update.json） | 偶尔 |
| `check.py` | 仅 Rust 类型检查（`cargo check`，不打包，速度快） | 开发时 |
| `dev.py` | 启动热更新开发模式（`tauri dev`） | 开发时 |
| `build_common.py` | 公共模块（MSVC 环境、版本号、update.json 生成），被以上脚本复用 | 勿直接运行 |
| `update_sign.py` | 更新清单 Ed25519 签名工具（生成密钥对 / 自检 / 单独签名），`build-update.py` 自动调用 | 首次发布前 |
| `.keys/` | 更新签名私钥（`*.key` 与 `scripts/` 均被 git 忽略），**绝不入库、外传** | 勿外传 |
| `.docs/` | 内部参考文档区（发布流程、生成的 update.json 等，随 scripts 一起被 git 忽略） | 勿直接运行 |

> 旧版 `.bat` 脚本（含 cmd.exe 的 UTF-8 中文 bug、硬编码旧项目路径等问题）已全部移除，功能由上述 Python 脚本替代。

---

## 📦 发布构建（推荐）

### 环境要求

| 依赖 | 版本 | 说明 |
|---|---|---|
| Python | 3.7+ | 运行构建脚本 |
| Node.js | 18+ | 前端构建 |
| pnpm | 9+ | 前端依赖管理 |
| Rust | 1.77+ | 后端编译（MSVC toolchain） |
| Visual Studio 2022 | 含 C++ 桌面开发 | 提供 MSVC 编译器（cl.exe） |
| cryptography | - | 更新清单签名（`pip install cryptography`），仅发布构建需要 |

### 使用方法

```bash
python scripts/build-update.py
```

脚本自动完成：

1. **加载 MSVC 编译环境**（自动探测 VS2022 安装位置，找不到会报错提示；非 Windows 平台自动跳过）
2. **剔除 MinGW** 并强制使用 `cl.exe`（避免 `libsqlite3-sys` 的 GNU ABI 链接冲突）
3. **版本号 patch +1**：当前 `0.1.7` → 新版本 `0.1.8`，同步写入三处：
   - `src-tauri/tauri.conf.json`（安装包命名）
   - `src-tauri/Cargo.toml`（`CARGO_PKG_VERSION`，应用内版本比对依据）
   - `package.json`（前端包版本）
4. **清理缓存**：`libsqlite3-sys`（防 GNU ABI 污染）+ `x-term`（cargo 不追踪 `tauri.conf.json` 变化，必须强制重编新版本号才会打进产物）
5. **前端依赖检查**：`node_modules` 缺失时自动 `pnpm install`
6. **交互输入更新说明**：提示 `请输入本次更新说明（直接回车使用默认文案）`，内容会写入 update.json 的 `notes` 字段
7. **构建安装包**：`npx tauri build --bundles nsis`（实时输出构建日志）
8. **生成更新清单**：计算安装包 sha256，用本地私钥签名，生成 `update.json`

> 未签名会被客户端直接拒绝：发布构建前需已生成签名密钥，见下方「签名密钥」。

### 签名密钥（首次发布前）

应用内置公钥（`src-tauri/src/updater.rs` 的 `UPDATE_PUBKEY`）校验清单签名，签名覆盖 `version` 与 `sha256`；私钥只留在发布机本地。

```bash
python scripts/update_sign.py genkey     # 生成密钥对，打印需内置到 updater.rs 的公钥
python scripts/update_sign.py check      # 自检：本地私钥与 updater.rs 内置公钥是否匹配
python scripts/update_sign.py selftest   # 自检：签名 → 验签
```

- 私钥默认在 `scripts/.keys/update-ed25519.key`（PKCS8 PEM，已 git 忽略），可用环境变量 `XT_UPDATE_SIGNING_KEY` 指向其他路径。
- **私钥丢失 = 无法再发布可被客户端接受的更新**，请离线备份；私钥泄露 = 攻击者可签发任意安装包，应立即换钥并发版。
- 换钥必须分两步：先发布一版内置新公钥的客户端，用户升级后再用新私钥签名，否则老客户端会拒绝新清单。

### 产物

```
src-tauri\target\release\bundle\nsis\X-Term_<新版本>_x64-setup.exe   # 安装包
scripts\.docs\update.json                                              # 更新清单（不对内的内部文档区）
```

> `update.json` 生成在 `scripts/.docs/` 目录（该目录随 scripts 一起被 git 忽略，不会入库），内容与上传到服务器的版本一致。

`update.json` 示例：

```json
{
  "version": "0.1.8",
  "notes": "X-Term 0.1.8 发布",
  "url": "https://qf99.tos-cn-beijing.volces.com/x-term/X-Term_0.1.8_x64-setup.exe",
  "sha256": "1bc39c3243e8d75af9987f92d3bd152b9dac9496ff05eef2376473dead16673e",
  "signature": "6L15ayQs6DJfo8FvpB0uxp5K6SwdMmLe1RdPTqkvGj+…（对 version 与 sha256 的 Ed25519 签名，base64）"
}
```

### 发布步骤

把 `X-Term_<新版本>_x64-setup.exe` 和 `scripts\.docs\update.json` 两个文件上传到：

```
https://qf99.tos-cn-beijing.volces.com/x-term/
```

应用内「设置 → 关于 → 检查更新」即可发现新版本并升级。

### macOS 版本

每个平台各有一份清单文件，放在同一个目录下，格式完全相同。客户端按自己的系统读取对应的文件：

| 平台 | 清单文件名 |
|---|---|
| Windows | `update.json`（不变） |
| macOS Intel | `update-darwin-x86_64.json` |
| macOS Apple Silicon | `update-darwin-aarch64.json` |

清单地址就是在配置的更新源上加平台后缀：设置页里填的仍然是 `…/x-term/update.json`，macOS 上会自动换成 `…/x-term/update-darwin-x86_64.json`。用户另外配置过更新源的，按同样的规则在文件名上加后缀。

发布步骤（需要在 Mac 上操作）：

1. 构建安装包，例如 Intel：`npx tauri build --bundles dmg --target x86_64-apple-darwin`。
2. 算出 `.dmg` 的 sha256。
3. 生成签名：`python scripts/update_sign.py sign --version <版本> --sha256 <sha256>`。
4. 手写 `update-darwin-x86_64.json`，字段与上面的 `update.json` 一致，`url` 指向 `.dmg`。
5. 把 `.dmg` 和清单上传到与 `update.json` 相同的目录。

注意事项：

- **只发了 Intel 包时**，Apple Silicon 上的应用通过 Rosetta 以 x86_64 运行，读到的也是 `update-darwin-x86_64.json`；以后发了 arm64 的包，再增加 `update-darwin-aarch64.json` 即可，客户端不用改。
- **macOS 目前只支持检测和下载，不支持一键安装**：点「安装」会提示安装包的路径，需要打开 `.dmg` 手动替换应用。
- **清单文件缺失时**，检查更新会报「更新清单返回状态码 404（update-darwin-x86_64.json）」，说明服务器上还没有这一份。

### 调试模式

只升版本号 + 生成 update.json，不执行编译（基于上一次构建产物）：

```bash
python scripts/build-update.py --no-build
```

### 注意事项

- **版本号连续递增**：每次运行都会在现有版本上 +1，如需跳版本请先手动修改 `src-tauri/tauri.conf.json` 的 `version` 字段，脚本会以它为基准。
- **非交互环境**（CI / 管道 / 无终端）：`input()` 会直接返回默认更新说明，不会卡住。
- **update.json 为 UTF-8 无 BOM**：应用端 `serde_json` 不识别 BOM，若手动编辑后乱码请检查编码。
- **版本清单地址**（应用内默认更新源）在 `src-tauri/src/config.rs` 的 `UpdateConfig::default()` 中，当前指向 `https://qf99.tos-cn-beijing.volces.com/x-term/update.json`。已配置过更新源的老用户可在「设置 → 关于」页面修改。
- **只接受 https**：更新源与安装包地址必须是 `https://`（重定向到非 https 也拒绝）。内网自建更新源需配置受信任证书，`http://` 地址在保存与检查更新时都会报错。
- **清单必须签名、sha256 必填**：缺 `signature`、签名不匹配、缺 `sha256` 的清单一律被拒绝；不要手工编辑 `update.json` 的 `version` / `sha256`，改了就要重新签名（`python scripts/update_sign.py sign --version <版本> --sha256 <sha256>`）。
- **兼容性**：0.1.79 之前的客户端不验签，读取带 `signature` 字段的新清单时会忽略该字段，不受影响。

---

## 🏗️ 纯构建（版本号不变）

```bash
python scripts/build.py
```

执行 release 构建（不升版本、不生成 update.json），产物与发布构建相同。

---

## 🧪 开发模式

```bash
python scripts/dev.py
```

启动热更新开发服务器（`tauri dev`），修改代码自动刷新，Ctrl+C 退出。

---

## 🔍 Rust 类型检查

```bash
python scripts/check.py
```

仅执行 `cargo check`，不生成产物，适合快速验证 Rust 代码能否编译。

---

## ❓ 常见问题

### 为什么脚本全部改为 Python？

cmd.exe 解析 UTF-8 编码的批处理文件存在已知 bug（多字节中文会导致命令行错乱），bat 里只能写英文。Python 源码本身即 UTF-8，中文提示、注释、日志均无限制；同时脚本逻辑（版本号解析、JSON 生成、sha256 计算）用 Python 更清晰可靠。

### 为什么需要 MSVC 而不是 MinGW？

`libsqlite3-sys`（sqlite3 原生库）通过 `cc` crate 编译。若误用 MinGW 的 gcc 会产生 GNU ABI 的 `.o`，与 MSVC 链接器冲突导致链接失败。脚本会从 PATH 中剔除 MinGW 目录并强制 `CC=cl.exe`。

### 为什么每次都要清理 x-term crate？

cargo 不会因为 `tauri.conf.json` 内容变化（如版本号）而重新编译，若不清理，会出现「安装包文件名是新版本、程序内部仍是旧版本」的问题。

### 构建失败排查

1. 确认 Visual Studio 2022 已安装且含「使用 C++ 的桌面开发」工作负载
2. 确认 `python --version` ≥ 3.7
3. 构建日志实时输出到终端；如需留档可自行重定向，例如 `python scripts/build-update.py | tee build.log`
4. 首次构建耗时较长（需编译全部 Rust 依赖），请耐心等待
