# macrdp 项目指南

## 项目结构

- MacRDP 是 macOS 14+ 原生 RDP 服务端。Rust 负责采集、编码、协议和输入。GUI 使用 Tauri 2、React、TypeScript 和 Vite。
- 根 `Cargo.toml` 管理 CLI 和共享 crates。`macrdp-server` 是 CLI 入口，`macrdp-core` 负责服务生命周期及各模块集成。采集、编码、输入、音频和剪贴板分别位于 `crates/macrdp-{capture,encode,input,audio,clipboard}`。
- `macrdp-ui/src-tauri/Cargo.toml` 是独立 Rust workspace。根目录的构建和测试不包含 GUI，GUI Rust 变更需要单独验证。
- GUI 在进程内调用 `macrdp-core`，构建不依赖 `macrdp-ui/build-cli.sh`。CLI 和 GUI 都能以 `--rdp-microphone` 启动同一可执行文件的麦克风辅助进程。排查多进程时按参数和监听端口区分角色。
- 两个 workspace 的 `[patch.crates-io]` 都将 `ironrdp-server` 指向 `crates/ironrdp-server-gfx`，将 `ironrdp-rdpeudp` 指向 `crates/ironrdp-rdpeudp`。改动依赖时核对两份 manifest 和 GUI 锁文件。`ironrdp-acceptor` 来自 crates.io，仓内的 `crates/ironrdp-acceptor-patched` 未接入构建。

## 工具链与构建入口

- 使用 Rust stable、Apple Command Line Tools 或完整 Xcode，以及 Node.js/npm。本地 `ironrdp-rdpeudp` 要求 Rust 1.94+，根 workspace 声明的 1.75 不足以构建整个项目。Swift 工具链及完整打包命令见 [README](README.md#从源码构建)。
- `.cargo/config.toml` 设置 `MACOSX_DEPLOYMENT_TARGET=14.0`。Swift 链接库搜索失败时，按当前工具链为单次命令指定 `LIBRARY_PATH`。将 `DYLD_LIBRARY_PATH` 指向旧 Swift 运行库会影响编译器和构建子进程。
- CI 用 `npm --prefix macrdp-ui ci` 按 `package-lock.json` 安装前端依赖。设置 `CARGO_TARGET_DIR` 后，GUI 的发布产物位于该目录的 `release/bundle/` 下。

以下命令从仓库根目录执行。

| 范围 | 入口 |
| --- | --- |
| CLI 构建 | `cargo build -p macrdp-server` |
| 前端类型检查及打包 | `npm --prefix macrdp-ui run build` |
| GUI Rust 构建 | `cargo build --locked --manifest-path macrdp-ui/src-tauri/Cargo.toml` |
| 优化构建 GUI 应用 | `CARGO_PROFILE_RELEASE_OPT_LEVEL=3 npm --prefix macrdp-ui run tauri -- build --bundles app -- --locked` |
| 优化构建 GUI 应用和 DMG | `CARGO_PROFILE_RELEASE_OPT_LEVEL=3 npm --prefix macrdp-ui run tauri -- build --ci --bundles app,dmg -- --locked` |

Tauri 打包会通过 `beforeBuildCommand` 自动执行前端构建。

### 现有脚本的限制

- GUI manifest 的 `[profile.release]` 默认 `opt-level = 0`。性能验证需使用上表的优化构建。Makefile 的 `MACRDP_CLI_PROFILE` 不会改变 GUI 的优化等级。
- `make check` 把输出传给 `tail -1`，会掩盖前序构建命令的失败状态，最后的“全部通过”不能作为验证依据。需要使用上表中的实际命令及其退出状态。
- `npm run tauri`、`tauri:build` 和 `tauri:install` 均经 `macrdp-ui/build.sh`。安装入口通过 `cargo metadata` 解析 GUI 目标目录。Makefile 的 `link-cli` 和旧的 `build-cli.sh` 仍写死仓内 `target/` 路径。
- Tauri GUI 的 `macrdp-ui/src-tauri/Cargo.lock` 纳入版本控制，发布时使用 `--locked`。更新 Tauri 或插件时，一并核对 `macrdp-ui/package-lock.json` 中对应前端包的主次版本。其他 workspace 的 Cargo.lock 仍默认忽略，`--offline` 需要已有依赖缓存。

## 测试与验证位置

按涉及的模块选择测试入口。

| 范围 | 入口 |
| --- | --- |
| 共享服务、配置、坐标映射和自适应控制 | `cargo test -p macrdp-core --lib` |
| RDP 协议、鉴权、封包和发送流水线 | `cargo test -p ironrdp-server --lib` |
| 可靠 UDP、丢包与乱序恢复 | `cargo test -p ironrdp-rdpeudp --lib` |
| 音频或剪贴板 | `cargo test -p macrdp-audio --lib` / `cargo test -p macrdp-clipboard --lib` |
| 采集或输入 | `cargo test -p macrdp-capture --lib` / `cargo test -p macrdp-input --lib` |
| 编码和像素转换 | `cargo test -p macrdp-encode --lib` |
| GUI Rust、托盘布局和配置持久化 | `cargo test --locked --manifest-path macrdp-ui/src-tauri/Cargo.toml --lib` |

- `crates/ironrdp-server-gfx/src/connection_tests.rs` 通过本地回环连接覆盖鉴权、画面、输入和重连。其中 `reliable_graphics_and_tcp_fallback` 覆盖 UDP 图形通道和协商失败时的 TCP 回退。
- `macrdp-encode` 的 `videotoolbox` 测试会建立真实硬件编码会话。采集颜色测试调用原生 API 但不启动采集，键盘事件测试只构造和检查事件，不注入输入。
- 前端没有 `npm test` 脚本。`npm run build` 只做类型检查和打包。界面交互、Dock/菜单栏、窗口恢复和真实采集与输入需要运行应用验证。采集和输入分别依赖屏幕录制与辅助功能权限。
- 在 `crates/macrdp-core/` 下，`src/privacy.rs` 管理辅助进程，`native/PrivacyWindow.swift` 创建遮罩，`src/display.rs` 将遮罩排除在远程采集之外。辅助进程失败时向连接返回错误，不能静默关闭保护。
- [隐私屏探针](docs/privacy-screen.md#中文) 的 `--preflight` 只读检查，`--check-focus` 使用透明窗口。**`--run` 和默认跳过的原生隐私屏测试会短暂遮黑本机屏幕。**

## 界面与本地化

- 主窗口与菜单栏弹窗是两个 WebView。`macrdp-ui/src/i18n/index.tsx` 先监听 `language-changed` 再读取 `get_language`，避免启动时旧值覆盖新选择。`zh.ts` 用 `typeof en` 校验与 `en.ts` 的键和参数。
- `macrdp-ui/src-tauri/src/ui_config.rs` 持久化 `system`、`zh` 或 `en`，默认跟随系统。原生授权引导由 `permissions.rs` 和 `permission_panel.m` 单独渲染，检查语言切换时也要覆盖该窗口。
- 主窗口和 300 点宽的弹窗优先用控件名称表达功能。已有上下文足够时不重复添加说明，仅在有歧义、特殊条件、重要行为差异或操作风险时补充简短提示。

## 运行行为与跨层接口

- 应用常驻菜单栏。`macrdp-ui/src-tauri/src/lib.rs` 在 `build()` 后、`run()` 前设置 `ActivationPolicy::Accessory`。仅有 `Info.plist` 的 `LSUIElement` 不足以覆盖窗口框架的默认策略。
- 关闭主窗口只隐藏窗口，服务继续运行。菜单栏与重复启动共用 `show_main_window`，恢复顺序为显示、取消最小化、聚焦。
- 主窗口和托盘弹窗共享服务状态。`macrdp-ui/src-tauri/src/` 下的 `commands.rs`、`event_bridge.rs` 和 `state.rs` 处理命令、事件和共享状态。后端串行执行启停，前端 `macrdp-ui/src/hooks/useServerStatus.ts` 以事件为主、轮询为补充，旧轮询结果不能覆盖新状态。
- Tauri 命令与事件的数据结构对应 `crates/macrdp-core/src/callbacks.rs`、GUI Rust 实现及 `macrdp-ui/src/lib/` 下的 `types.ts`、`ipc.ts`。新增前端 Tauri 能力时检查 `macrdp-ui/src-tauri/capabilities/`，不要只修改生成的 schema 文件。
- 显示和输入涉及 RDP 像素、采集内容区域与 macOS 逻辑坐标。`crates/macrdp-core/src/display.rs` 将同一采集帧的内容区域和逻辑尺寸传给同目录 `handler.rs` 的坐标映射，Retina 缩放及黑边不能仅按桌面宽高推算。
- 键盘同步和断开会清理远端按键状态。`crates/macrdp-input/src/mouse.rs` 的 `apply_modifiers` 只用映射结果替换 Control 和 Command，点击、拖动和滚轮仍可能继承系统的 Option 或 Shift。`keyboard.rs` 的 `modifier_remaps_are_directional_and_do_not_chain` 显式保留了本机 Option。排查时分别检查远端映射和鼠标事件标志，统一替换会影响本机键盘配合远端鼠标的操作。

## 传输与性能排查

- 连接从 TCP 开始。`crates/ironrdp-server-gfx/src/multitransport.rs` 负责选路，仅图形通道可迁移至可靠 UDP，双向音频仍走 TCP。UDP 建立失败可继续使用 TCP，图形迁移后断链则需要重连。当前路径看 `Metrics.udp_graphics`，丢包恢复和发送节奏看 `crates/ironrdp-rdpeudp/src/path.rs`。
- 编码准备与发送通过容量为 1 的队列重叠执行，实现在 `crates/ironrdp-server-gfx/src/server.rs`。调整流水线时保留帧顺序、背压和 resize/断开时的结束处理。
- `crates/ironrdp-server-gfx/src/gfx.rs` 按完成的画面写入和采样时长计算 FPS，按当前封包的实际载荷累计流量。`crates/macrdp-core/src/server.rs` 输出指标。前端的 `latency_ms` 是画面确认往返耗时，`net_ms` 是传输层往返耗时。
- `crates/macrdp-core/src/bitrate_controller.rs` 调整码率和帧率，`bitrate_controller/bandwidth.rs` 分路径估算带宽。区分实际码率 `bitrate_kbps`、上限 `ceiling_bps`、需求 `demand_bps` 和估值 `available_bps`。低流量只能证明带宽下限，UDP 本地入队也不代表对端已收到。
- 网络状态由 `crates/ironrdp-server-gfx/src/gfx/delivery.rs` 在每秒采样时更新。主窗口、弹窗和菜单栏共用 `bandwidth.quality`，空闲时可沿用本次连接的 `reference`。`bandwidth.state` 表示估算器内部状态。显示评级不参与调码，打开窗口或轮询也不应推进恢复计数。
- 音频输出从屏幕采集进入 `macrdp-audio`，再由 `crates/ironrdp-server-gfx/src/sound.rs` 跟踪发送与确认。重建采集流时需重新读取当前连接的 `shared_audio_tx`。
- 远端麦克风从 `crates/ironrdp-server-gfx/src/audio_input.rs` 进入 `crates/macrdp-audio/src/` 的 `microphone.rs` 和 `microphone.c`，再到 HAL 驱动。输出确认耗时和麦克风收包间隔都无法直接测出物理设备端到端延迟。
- GUI 启动时可用 `MACRDP_PERF_LOG=debug` 单独开启 `macrdp_perf`。GUI 每次启动都会清空系统临时目录中的 `macrdp-logs.jsonl`，复查故障时先读取原日志。CLI 在当前目录写 `macrdp.log`。

## 配置与打包

- CLI 未指定 `--config` 时依次查找 `./config.toml`、`~/.config/macrdp/config.toml` 和 `~/Library/Application Support/macrdp/config.toml`。全部缺失时 `config_dir()` 默认选最后一个目录。TLS 文件默认位于该函数返回目录的 `tls/` 下。
- GUI 独立读取 `~/.macrdp/config-ui.toml`，由 `ui_config.rs` 转成服务配置。运行配置和 TLS 文件可能包含凭据，测试配置可参考 `config.example.toml` 或 `config.zh.example.toml`。
- 本地打包由 `macrdp-ui/build.sh` 为应用和内置麦克风驱动解析 `APPLE_SIGNING_IDENTITY`，支持项目开发签名 `macrdp-dev`。驱动随应用分发，构建和覆盖应用都不会安装系统 HAL 驱动。
- `npm --prefix macrdp-ui run tauri:install` 会构建并写入 `/Applications/macrdp.app`。`install.swift` 要求应用标识为 `com.macrdp.app`，拒绝临时签名，覆盖前双向检查新旧签名要求。安装不重启进程，验证更新时需核对实际运行的可执行文件和监听端口。
- [发布工作流](.github/workflows/release.yml) 校验 `macrdp-ui/` 下的 `package.json`、`src-tauri/Cargo.toml`、`src-tauri/tauri.conf.json` 版本一致。推送匹配版本的 `v<版本号>` 标签会触发构建并创建 Release 草稿，正式发布是独立步骤。
- 公开构建显式设置 `APPLE_SIGNING_IDENTITY=-`。[发布包校验脚本](scripts/verify-release-dmg.sh) 要求 `CARGO_TARGET_DIR/release/bundle/dmg/` 中只有一个 DMG。脚本验证镜像、只读挂载比对应用，核验应用和驱动的临时签名、架构、应用版本及 `LSUIElement`，再生成 `SHA256SUMS`。本地证书签名包不适用该临时签名检查。
