# macrdp

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](https://www.gnu.org/licenses/gpl-3.0)
[![Rust](https://img.shields.io/badge/Rust-stable-orange.svg)](https://www.rust-lang.org/)
[![macOS](https://img.shields.io/badge/macOS-14%2B-black.svg)](https://www.apple.com/macos/)
[![Apple Silicon](https://img.shields.io/badge/Apple%20Silicon-Supported-green.svg)](#)

**[English](README_EN.md)** | 中文

**macOS 远程桌面服务端**

原生 macOS RDP 服务端。从 Windows、Linux、iOS 或 Android 远程连接你的 Mac — 支持任何标准 RDP 客户端，如 Windows 远程桌面 (mstsc)、Microsoft Remote Desktop、FreeRDP。

> **为什么选 macrdp？** macOS 没有内置 RDP 服务端，自带的 VNC 又慢又模糊。macrdp 让你的 Mac 拥有一流的远程桌面体验 — 快速、清晰、开箱即用兼容所有 RDP 客户端。

---

## 功能特性

- **标准 RDP 协议** — 兼容任何 RDP 客户端，客户端无需安装特殊软件
- **硬件加速编码** — 通过 Apple VideoToolbox GPU 加速 H.264，Apple Silicon 上低延迟
- **高保真色彩** — AVC444 模式像素级色彩还原（RDP 10）
- **完整键鼠支持** — 104 键映射、数字键盘、修饰键、滚轮，完整输入注入
- **HiDPI / Retina 支持** — 2x/3x 倍率采集，远程 4K 高清显示
- **多屏远控** — 会话内选择一块屏幕，或按本机排列显示全部屏幕
- **灵活配置** — 分辨率、帧率、码率、编码器、质量预设，简单 TOML 配置
- **安全连接** — NLA/CredSSP 认证 + 自动生成 TLS 证书
- **锁屏采集** — 锁屏时自动切换 CoreGraphics 回退

---

## 环境要求

- **macOS 14+**（Sonoma 或更高版本，ScreenCaptureKit 所需）
- **Rust stable**（已验证 Rust 1.99.1；依赖的最低版本要求可能高于 workspace 声明的 1.75）
- **Apple Command Line Tools 或完整 Xcode**，提供 Clang、macOS SDK 和 **Swift 5.9+**。完整 Xcode 不是必需；已使用 Command Line Tools 27、Swift 6.4 完成 CLI、GUI 和 DMG 构建。
  可用以下只读命令检查当前工具链：
  ```bash
  xcode-select -p
  swift --version
  xcrun --sdk macosx --show-sdk-path
  ```
  屏幕采集依赖通过 Swift Package Manager 编译，因此需要可用的 `swift build`，而不是仅存在 `xcodebuild` 命令。不要将 `DYLD_LIBRARY_PATH` 指向旧版 Swift 回溯部署库，以免干扰 Rust 和 Swift 子进程。
- **Node.js 和 npm**（GUI 构建需要；已验证 Node.js 22、npm 10）
- 运行时需要屏幕录制权限（系统设置 > 隐私与安全性）和辅助功能权限（键盘鼠标注入）

---

## 快速开始

```bash
# 编译
cargo build --release

# 运行
cargo run --release --bin macrdp-server

# 从任意 RDP 客户端连接 → Mac-IP:3389
```

---

## 配置

复制 `config.example.toml` 为 `config.toml` 并按需修改：

```toml
# 网络
port = 13389

# 认证
username = "admin"
password = "123456"

# 显示
width = 0          # 0 = 自动检测
height = 0
frame_rate = 60
hidpi_scale = 2    # Retina 上 2 倍缩放获得 4K

# 编码
quality = "high_quality"    # low_latency / balanced / high_quality
encoder = "hardware"        # hardware (GPU) / software (CPU)
chroma_mode = "avc420"      # avc420 (兼容) / avc444 (最佳画质)
bitrate_mbps = 50           # 目标码率 (Mbps)

# 日志
log_level = "info"          # trace / debug / info / warn / error
```

配置搜索顺序:
1. `./config.toml`
2. `~/.config/macrdp/config.toml`
3. `~/Library/Application Support/macrdp/config.toml`

默认生成的 TLS 证书保存在所选配置目录的 `tls/` 下；没有找到配置文件时，使用用户配置目录（macOS 为 `~/Library/Application Support/macrdp`），不向应用启动时的工作目录写入证书。

GUI 设置独立保存在 `~/.macrdp/config-ui.toml`。

### 远程显示器

设置页的“显示”和菜单栏弹窗提供“远程画面”选择。可跟随主屏、选择某一块屏幕，或显示全部屏幕。保存后应用于当前连接，并作为下次启动的默认值。连接内还可使用原始远程按键 `Ctrl + Alt + Shift + 1…9` 选择按列表排序的屏幕，`Ctrl + Alt + Shift + 0` 显示全部；快捷键只改变当前运行状态，不覆盖保存的默认值，录制按键映射时不触发切屏。

全部屏幕合成为一张 RDP 画布，保留左右、上下位置及屏幕间空隙。此方式使用普通 RDP 画面传输，不要求客户端提供多显示器扩展；不会在客户端自动创建两个独立窗口。切屏时保留当前连接的画布尺寸，画面等比缩放并留黑边。新的 Auto 连接按选定屏幕计算尺寸，再沿用客户端分辨率协商。双屏需要额外的画面合成和带宽。

选择按显示器 UUID 保存；显示器断开时回退主屏，重新接入后恢复。采集和鼠标使用同一屏幕布局，支持位于主屏左侧或上方的负坐标。切屏不改变 macOS 的扩展、镜像、分辨率或窗口位置。

单屏 RDP 会话连接成功后，本机的扩展屏幕会临时镜像为一个桌面，随后开始采集。断开或应用退出后恢复登录会话的显示布局。切换可能引起短暂闪屏、显示模式变化和窗口重排。是否单屏按客户端为本次连接声明的屏幕布局判断，传统客户端省略屏幕布局时按单屏处理。已为单一桌面或客户端声明多屏时保持原布局。镜像由 macOS 的应用级临时配置管理，若系统拒绝镜像则报告连接错误。

### 隐私屏

设置页的“显示”和菜单栏弹窗提供“隐私屏”开关，默认关闭；CLI 配置为 `privacy_screen = true`。开启后，已认证的远程连接会遮黑本机全部屏幕，远端采集排除这些遮罩。连接中切换开关立即生效；关闭开关、断开连接、停止服务或退出应用都会撤掉遮罩。它不修改显示器配置，也不阻止本机键盘鼠标输入。

遮罩使用独立、非激活的原生窗口，不抢占前台焦点。若遮罩进程异常退出或 ScreenCaptureKit 无法继续排除遮罩，该连接会结束并清理遮罩；隐私屏启用时不使用无法排除窗口的 CoreGraphics 备用采集。系统录屏状态提示仍然可见。系统锁屏、安全界面和屏幕录制授权提示不属于普通桌面遮罩的保证范围。

`scripts/privacy-screen-probe.swift` 复用正式功能的窗口和启动代码。`--preflight` 只读检查权限、锁屏和屏幕唤醒状态；本机需已解锁且所有屏幕点亮。`--check-focus` 用透明窗口验证焦点。`--run` 显示标记、短暂遮黑并验证遮罩排除，最多 10 秒自动退出；已有远控可能看到测试窗口，运行前请安排好测试时机。

```bash
swiftc -parse-as-library crates/macrdp-core/native/PrivacyWindow.swift scripts/privacy-screen-probe.swift -o /tmp/privacy-screen-probe
/tmp/privacy-screen-probe --preflight
/tmp/privacy-screen-probe --check-focus
# 仅在同意短暂遮挡后执行：
/tmp/privacy-screen-probe --run
```

探针验证普通桌面的窗口排除和焦点；原生回归测试另覆盖开关、连接清理和辅助进程退出，同样会短暂遮挡屏幕：

```bash
cargo test -p macrdp-core --lib privacy -- --ignored --test-threads=1
```

系统锁屏、空间切换、全屏应用和显示器插拔仍需针对对应场景验收。

### 按键映射

在主窗口的“按键映射”页添加、编辑或删除映射。点击“原按键”和“映射为”分别录入单键或组合键，也可通过“选择按键”搜索特殊键和设置修饰键。录入时松开按键完成，Esc 取消，Tab 离开；切换窗口或离开页面会停止录入。远程录入原按键时采集映射前的输入，不执行该按键。多条规则同时生效；保存后立即应用于当前连接，无需重启软件或重新连接，重启后仍会读取已保存的规则。

自定义规则初始为空，未匹配的按键保留原有映射（Ctrl → Control、Alt → Command、Win → Option）。组合键按远程原始输入精确匹配修饰键，并优先于单键规则；单键规则保留同时按住的其他修饰键。

---

## 项目结构

```
crates/
├── macrdp-server/       主服务端程序
├── macrdp-capture/      屏幕采集
├── macrdp-input/        键鼠注入
├── macrdp-encode/       视频编码
├── ironrdp-server-gfx/  RDP 协议层 (IronRDP fork)
└── ironrdp-acceptor-patched/
                         RDP 连接接受器
```

---

## 致谢

本项目的诞生离不开以下优秀的开源项目，在此致以诚挚的敬意：

- **[IronRDP](https://github.com/Devolutions/IronRDP)** — 纯 Rust RDP 协议实现。macrdp 的协议栈基于 ironrdp-server 的 fork，添加了 GFX/AVC444 扩展。
- **[FreeRDP](https://github.com/FreeRDP/FreeRDP)** — 开源 RDP 参考实现。其 AVC444 双流编码方案和 YUV444 B 区域拆分算法是 macrdp 实现的重要参考。
- **[RustDesk](https://github.com/rustdesk/rustdesk)** — 使用 Rust 编写的开源远程桌面软件。其跨平台屏幕采集和输入注入的架构思路给予了很大启发。

---

## 许可证

本项目采用 **GNU 通用公共许可证 v3.0** 授权 — 详见 [LICENSE](LICENSE)。任何基于本项目的衍生作品必须同样以 GPLv3 开源。

---

<details>
<summary><b>关键词</b></summary>

macOS RDP 服务端, Mac 远程桌面, Mac 远程桌面服务端, 远程桌面协议 macOS, 从 Windows 连接 Mac, 从 Linux 连接 Mac, 从安卓连接 Mac, 远程控制 Mac, Mac 远程访问, Mac 屏幕共享, Apple Silicon 远程桌面, VNC 替代方案, macOS 远程桌面方案, macOS RDP server, Mac remote desktop server, RDP server for Mac, connect to Mac from Windows, remote control Mac, VNC alternative Mac

</details>
