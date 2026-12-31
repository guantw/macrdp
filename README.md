# MacRDP

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](https://www.gnu.org/licenses/gpl-3.0)
[![Rust](https://img.shields.io/badge/Rust-stable-orange.svg)](https://www.rust-lang.org/)
[![macOS](https://img.shields.io/badge/macOS-14%2B-black.svg)](https://www.apple.com/macos/)
![Apple Silicon](https://img.shields.io/badge/Apple%20Silicon-Supported-green.svg)

中文 · [English](README_EN.md) · [下载与安装](#下载与安装) · [快速开始](#快速开始) · [使用指南](#使用指南) · [常见问题](#常见问题)

**用 Windows 自带的远程桌面控制 Mac。** MacRDP 是一款原生 macOS RDP 服务端，支持通过 RDP 客户端操作 Mac 当前的桌面。关闭主窗口后，服务继续运行，仍可从菜单栏管理连接。

> **维护状态（LTS）**：`v1.2.0` 起 MacRDP 进入长期稳定维护阶段，后续以问题修复和 macOS 新版本适配为主，暂无重大新特性规划。目前规划的核心功能已基本完成；在保持兼容 Windows `mstsc` 等标准 RDP 客户端的前提下，受限于标准 RDP 协议本身与 macOS 采集接口，后续继续迭代的空间有限，项目适合在局域网或低丢包网络下配合原生 RDP 客户端使用。

<p align="center">
  <img src="docs/images/dashboard.png" width="76%" alt="控制台显示服务状态、码率和编码耗时曲线、帧率及活跃连接">
  <img src="docs/images/menu-bar.png" width="23%" alt="菜单栏弹窗显示连接指标、远程画面、隐私屏和服务控制">
</p>

*控制台与菜单栏弹窗。图中的连接信息和性能数据为示例。*

## 功能特性

- **画面**　支持 VideoToolbox 硬件编码、H.264、AVC420 和 AVC444，可调整分辨率、帧率和码率。实际可用模式取决于客户端协商结果。
- **网络**　自动选择 TCP 或可靠 UDP 传输画面。可在控制台查看可用视频带宽、预计需求和实际码率。
- **多显示器与隐私屏**　远程切换显示器、查看全部屏幕，或在远控期间遮黑 Mac 本机屏幕。
- **键鼠与剪贴板**　支持单键和组合键映射，双向复制文本、截图和文件。
- **音频**　在客户端听到 Mac 的声音，也可以把客户端麦克风转发给 Mac 上的语音输入或会议应用。
- **服务管理**　支持中英文界面切换（默认跟随系统）、登录自启、静默启动、远程重启服务和断开后自动锁屏。可在菜单栏查看网络状态与帧率，在控制台查看连接和流量。
- **连接与认证**　支持 NLA/CredSSP 认证，首次使用时可自动生成 TLS 证书。

## 下载与安装

DMG 适用于 **Apple Silicon Mac（M 系列），macOS 14 Sonoma 或更高版本**。安装 DMG 无需开发工具。

1. 在 [GitHub Releases](https://github.com/guantw/macrdp/releases) 选择正式版本，下载 `macrdp-<版本号>-arm64.dmg` 和 `SHA256SUMS`。在两个文件所在目录运行 `shasum -a 256 -c SHA256SUMS`，确认结果为 `OK`。若尚无安装包，可[从源码构建](#从源码构建)。
2. 打开 DMG，将 `macrdp.app` 拖到“应用程序”，再从“应用程序”打开。
3. 应用使用临时签名（ad hoc），未经 Apple 公证。如果 macOS 提示无法验证开发者，请先确认来源和校验结果。确认可信后，可按 [Apple 的说明](https://support.apple.com/zh-cn/102445)在“系统设置 → 隐私与安全性”中选择“仍要打开”。
4. 进入 MacRDP 的“权限”页，按提示授予**屏幕录制**和**辅助功能**权限，分别用于传送画面和控制键鼠。如系统提示退出并重新打开，请按提示操作。

> **升级前请确保能在 Mac 本机操作。** 更换应用后可能需要重新授权，届时远程画面或键鼠可能失效。处理方法见[常见问题](#常见问题)。

## 快速开始

1. **在 Mac 上设置凭据。** 打开“设置 → 安全”，确认用户名（默认 `macrdp`），设置专用于远程连接的强密码。这里使用 MacRDP 的账号，与 macOS 登录账号相互独立。
2. **启动服务。** 在“控制台”点击“启动”，确认显示“运行中”和监听端口（默认 `3389`）。在 Mac 的网络设置中查看当前 IP 地址。
3. **从 Windows 连接。** 按 `Win + R`，输入 `mstsc` 并回车。在“计算机”中填写 Mac 的地址，例如 `192.168.1.20:3389`。点击“连接”，输入第一步设置的用户名和密码。

建议先在同一局域网内连接。使用其他 RDP 客户端时，填写相同的地址和凭据。

## 使用指南

### 画面传输与网络状态

在“设置 → 网络 → 画面传输”中选择模式。大多数情况下保留**自动选择**即可。更改模式后需要重启 RDP 服务，当前连接会断开。

| 模式 | 适用场景 |
| --- | --- |
| 自动选择 | 先通过 TCP 建立连接，再根据客户端支持情况和链路表现决定是否将画面切换到可靠 UDP。 |
| 仅 TCP | 转发工具只支持 TCP，或需要排查 UDP 连接问题。 |
| 优先 UDP | 已确认网络和客户端支持 UDP，希望优先使用它传输画面。UDP 未能建立时仍可使用 TCP。 |

使用端口转发时，TCP 必须可用。要使用 UDP，转发工具还需支持同一端口号的 UDP 流量。音频仍通过 TCP 传输。如果正在使用的 UDP 链路中断，客户端需要重新连接才能恢复 TCP 画面。若客户端没有自动重连，请手动重连。

点击菜单栏的信号图标，在弹窗中展开网络状态即可查看详情。**当前视频码率**随画面变化，桌面静止时很低也属正常。**可用视频带宽**是估算值，“上次”表示沿用本次连接中较早的测量结果。

### Windows 远程桌面配置

在“远程桌面连接 → 显示选项 → 本地资源”中设置键盘、远程音频和剪贴板。也可以用文本编辑器修改已保存的 `.rdp` 文件，按需添加或替换以下同名配置，保存后重新连接。

```ini
audiomode:i:0
audiocapturemode:i:1
redirectclipboard:i:1
keyboardhook:i:1
```

| 配置项 | 上述取值的效果 |
| --- | --- |
| `audiomode` | 在 Windows 上播放 Mac 的声音。 |
| `audiocapturemode` | 将 Windows 的录音输入转发到 Mac。 |
| `redirectclipboard` | 允许两端共享剪贴板。 |
| `keyboardhook` | 远程窗口获得焦点时，将 Windows 组合键交给远端处理，包括 `Alt + Tab`。若只想在全屏时转发，改为 `keyboardhook:i:2`。 |

更多选项见 [Microsoft 的 RDP 属性说明](https://learn.microsoft.com/zh-cn/azure/virtual-desktop/rdp-properties)。

### 按键映射

| Windows 键盘 | Mac 默认映射 | 使用示例 |
| --- | --- | --- |
| Ctrl | Control ⌃ | 按住 Ctrl 再左击可打开上下文菜单 |
| Alt | Command ⌘ | `Alt + C` 复制，`Alt + V` 粘贴 |
| Win（界面显示为 Meta） | Option ⌥ | `Win + ←` 按词向左移动光标 |

在“按键映射”页录入“原按键”和“映射为”，也可以通过“选择按键”搜索特殊键。例如，想沿用 Windows 的复制习惯，可以把 `Ctrl + C` 映射为 `Command + C`。

松开按键完成录入，按 Esc 取消。保存后当前连接立即生效。组合键按远端原始修饰键精确匹配，优先于单键规则。未匹配的按键沿用默认映射。

### 音频与麦克风

**播放 Mac 的声音**时，在客户端选择“在此计算机上播放”。双方支持时，48 kHz 立体声可使用 ADPCM 压缩以减少带宽占用，否则使用 PCM。如果还要用 Windows 麦克风在 Mac 上听写，请完成以下设置。

1. **在 Mac 上安装虚拟麦克风。** 若已安装可跳过。在访达中右击 `macrdp.app`，选择“显示包内容”，打开 `Contents/Resources`，选中 `macrdpMicrophone.driver` 并按 `Command + C` 复制。用 `Command + Shift + G` 前往 `/Library/Audio/Plug-Ins/HAL/`，按 `Command + V` 粘贴。安装需要管理员权限，对这台 Mac 上的所有用户生效。按 [Apple 的驱动加载说明](https://developer.apple.com/documentation/coreaudio/creating-an-audio-server-driver-plug-in)重启 Mac。
2. **在 Windows 上启用录音。** 确认所需麦克风可用，在“本地资源 → 远程音频 → 设置”中选择“从此计算机录制”，或使用上面的 `audiocapturemode:i:1`。重新连接。
3. **在 Mac 上检查输入。** 收到客户端音频后，`macrdp Microphone` 才会出现。MacRDP 会尝试将其设为默认输入。如果应用固定使用其他麦克风，请在应用中手动选择它。断开后，若它仍为默认输入，MacRDP 会尝试恢复之前的设备。

### 剪贴板与文件传输

启用剪贴板重定向后，可以在两端复制粘贴文字和图片。传文件时，在 Windows 文件资源管理器或 Mac 访达中复制文件，到另一端的目标文件夹粘贴。默认单个文件上限为 100 MiB。

### 多显示器

在“设置 → 显示”或菜单栏的“远程画面”中选择跟随主屏、指定显示器或全部屏幕。选择立即生效并保存。指定显示器断开时回退到主屏，重新接入后恢复。

- `Ctrl + Alt + Shift + 1…9` 按列表顺序切屏，`Ctrl + Alt + Shift + 0` 显示全部。快捷键使用客户端原始按键，仅临时切换，不覆盖已保存的选择。
- “全部屏幕”按 Mac 的布局合成一张远程画面。切屏时保留当前连接的画布尺寸，等比缩放后可能出现黑边。
- 如果客户端声明单屏或没有提供屏幕布局，Mac 上的扩展显示器会临时镜像为一个桌面，可能短暂闪屏或重排窗口。断开或退出后恢复原显示布局。要保留扩展布局，请使用支持并声明多屏的客户端配置。

### 隐私屏

在“设置 → 显示”或菜单栏中开启“隐私屏”。连接通过认证后，本机所有屏幕会被遮黑，远端仍能看到桌面。关闭开关、断开、停止服务或退出应用都会撤掉遮罩。

隐私屏默认关闭。它不会禁用本机键鼠，也不能保证遮住锁屏、安全界面或系统授权提示。系统录屏标志仍可能可见。如果无法继续从远程画面中排除遮罩，连接会结束并清理遮罩。

### 日常管理

- **切换语言**　MacRDP 默认跟随系统语言。在“设置 → 通用 → 语言”中可切换简体中文或 English，立即生效，不会断开当前连接。
- **登录后直接可连**　在“设置 → 通用”中同时开启“登录时自动打开 macrdp”和“打开 macrdp 时启动 RDP 服务”。“静默启动”只决定启动时是否隐藏主窗口。
- **重启服务**　在控制台或菜单栏点击重启按钮。当前连接会断开，服务重新启动后可重连。留空密码会在重启时生成新的临时密码，请提前设置固定密码。
- **远控结束后**　在“设置 → 安全”中选择保持现状、恢复连接前状态、关闭显示器、锁定屏幕或锁定并关闭显示器。
- **查看性能**　连接后，菜单栏依次显示网络信号和实际帧率。绿色四格表示良好，黄色两格表示一般，红色一格表示较差。点击可查看画面确认耗时、码率、编码耗时、网络往返时间和流量。
- **检查更新**　在“关于”页点击“检查更新”，发现新版本后可前往 GitHub 下载。

## 常见问题

**升级后权限开关已打开，仍然看不到画面或无法控制？**

请在 Mac 本机操作。没有画面时检查屏幕录制，键鼠无效时检查辅助功能。系统可能保留了旧版应用的授权。

1. 如果系统提示重新打开应用，请先按提示操作。仍未授权时，在“权限”页点击对应的“打开系统设置”。
2. 若开关已打开但仍无效，选中旧的 `macrdp` 条目并点“−”。从浮窗拖入当前应用，或用列表的“+”添加。
3. 打开对应开关。MacRDP 会自动复查权限。

**无法连接或重启后无法登录？**

确认控制台显示“运行中”，核对 Mac 的 IP、端口和 MacRDP 用户名。若使用临时密码，重启后旧密码会失效。仅登录自启或静默启动不会自动启动 RDP 服务。

**快捷键被 Windows 截获？**

确认远程窗口有焦点，检查 `keyboardhook` 及[按键映射](#按键映射)。例如，默认按 `Ctrl + Alt` 会向 Mac 发送 Control + Command。

**找不到远程麦克风？**

确认[虚拟麦克风已安装](#音频与麦克风)、Windows 允许远程桌面使用麦克风，并且已启用录音重定向。重新连接后再查看 Mac 的“系统设置 → 声音 → 输入”。断开时该设备不会常驻。

## 从源码构建

安装 Rust stable 和 Apple Command Line Tools（或 Xcode），确认包含 macOS SDK、Clang、Swift 5.9+ 和 Swift Package Manager。构建图形应用还需要 Node.js 和 npm，发布流程使用 Node.js 22。在仓库根目录执行以下命令。

```bash
npm --prefix macrdp-ui ci
LIBRARY_PATH="$(dirname "$(xcrun --find swiftc)")/../lib/swift/macosx:$(xcrun --sdk macosx --show-sdk-path)/usr/lib/swift" \
  CARGO_PROFILE_RELEASE_OPT_LEVEL=3 \
  npm --prefix macrdp-ui run tauri -- build --ci --bundles app,dmg -- --locked
```

默认产物位于 `macrdp-ui/src-tauri/target/release/bundle/`。若设置了 `CARGO_TARGET_DIR`，请在该目录下查找 `release/bundle/`。构建步骤不会安装应用或驱动。打包和校验流程见[发布工作流](.github/workflows/release.yml)，隐私屏测试见[开发说明](docs/privacy-screen.md#中文)。

**本机重复安装**　请保留原签名证书和私钥。上述打包命令优先使用显式指定的 `APPLE_SIGNING_IDENTITY`，本机有唯一的 `macrdp-dev` 身份时会自动选用它。临时签名无法保证更新后沿用授权。公开发布仍用临时签名。

在相同构建环境下，`npm --prefix macrdp-ui run tauri:install` 会构建并安装到 `/Applications/macrdp.app`。安装脚本拒绝临时签名，覆盖前会双向校验新旧应用的签名身份。手动拖拽覆盖会绕过检查。安装后请自行退出并重开应用，退出会断开当前连接。

## CLI 配置

命令行服务和图形应用可独立运行。图形应用将设置保存在 `~/.macrdp/config-ui.toml`。如需运行 CLI，请先创建 `config.toml`，并确保端口未被其他服务占用。

```toml
port = 3389
transport = "auto"  # 可选 auto、tcp、prefer_udp
frame_rate = 60
resolution = "3840x2160"
encoder = "auto"
chroma_mode = "avc420"
bitrate_mbps = 50
privacy_screen = false
```

```bash
cargo build --release -p macrdp-server
cargo run --release --bin macrdp-server -- --config ./config.toml
```

- 示例指定 4K 分辨率，改为 `resolution = "auto"` 可自动选择。`encoder` 也可设为 `"hardware"` 或 `"software"`。
- 省略凭据时，CLI 会在终端打印临时用户名和密码。要固定凭据，请同时设置 `username` 和 `password`，妥善保管配置文件。
- 省略 `--config` 时依次查找 `./config.toml`、`~/.config/macrdp/config.toml` 和 `~/Library/Application Support/macrdp/config.toml`。自动生成的 TLS 文件保存在所选配置目录的 `tls/` 下，未找到配置时使用最后一个目录。

## 项目结构

```text
macrdp-ui/                          Tauri 应用与 React 界面
crates/
├── macrdp-server/                  命令行入口
├── macrdp-core/                    服务生命周期与会话管理
├── macrdp-capture/                 屏幕采集
├── macrdp-encode/                  视频编码
├── macrdp-input/                   键鼠输入与按键映射
├── macrdp-audio/                   音频转发与虚拟麦克风驱动
├── macrdp-clipboard/               剪贴板与文件传输
├── ironrdp-server-gfx/             RDP 服务与图形传输
└── ironrdp-rdpeudp/                可靠 UDP 传输与链路反馈
```

## 致谢

本项目的诞生离不开以下优秀的开源项目，在此致以诚挚的敬意：

- **[IronRDP](https://github.com/Devolutions/IronRDP)** — 纯 Rust RDP 协议实现。macrdp 的协议栈基于 ironrdp-server 的 fork，添加了 GFX/AVC444 扩展。
- **[FreeRDP](https://github.com/FreeRDP/FreeRDP)** — 开源 RDP 参考实现。其 AVC444 双流编码方案和 YUV444 B 区域拆分算法是 macrdp 实现的重要参考。
- **[RustDesk](https://github.com/rustdesk/rustdesk)** — 使用 Rust 编写的开源远程桌面软件。其跨平台屏幕采集和输入注入的架构思路给予了很大启发。

## 许可证

项目采用 [GNU 通用公共许可证 v3.0](LICENSE)。
