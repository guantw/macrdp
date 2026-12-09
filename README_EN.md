# macrdp

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](https://www.gnu.org/licenses/gpl-3.0)
[![Rust](https://img.shields.io/badge/Rust-stable-orange.svg)](https://www.rust-lang.org/)
[![macOS](https://img.shields.io/badge/macOS-14%2B-black.svg)](https://www.apple.com/macos/)
[![Apple Silicon](https://img.shields.io/badge/Apple%20Silicon-Supported-green.svg)](#)

English | **[中文](README.md)**

**macOS Remote Desktop Server**

A native RDP server for macOS. Remote into your Mac from Windows, Linux, iOS, or Android — using any standard RDP client like Windows Remote Desktop (mstsc), Microsoft Remote Desktop, or FreeRDP.

> **Why macrdp?** macOS has no built-in RDP server. VNC is slow and blurry. macrdp gives your Mac a first-class remote desktop experience — fast, sharp, and compatible with every RDP client out of the box.

---

## Features

- **Standard RDP protocol** — works with any RDP client, no special software needed on the client side
- **Hardware-accelerated encoding** — GPU-powered H.264 via Apple VideoToolbox, low latency on Apple Silicon
- **High fidelity color** — AVC444 mode for pixel-perfect color reproduction (RDP 10)
- **Full keyboard & mouse** — complete input injection with 104-key mapping, numpad, modifiers, scroll
- **HiDPI / Retina support** — capture at 2x/3x resolution for sharp 4K remote display
- **Multiple displays** — switch the captured display during a session or view every display in its desktop position
- **Configurable** — resolution, frame rate, bitrate, encoder, quality presets, all via simple TOML config
- **Secure** — NLA/CredSSP authentication with auto-generated TLS certificates
- **Lock screen capture** — automatic CoreGraphics fallback when the screen is locked

---

## Requirements

- **macOS 14+** (Sonoma or later, required by ScreenCaptureKit)
- **Rust stable** (verified with Rust 1.99.1; dependencies may require a newer compiler than the workspace's declared 1.75)
- **Apple Command Line Tools or full Xcode**, providing Clang, the macOS SDK, and **Swift 5.9+**. Full Xcode is not required; CLI, GUI, and DMG builds have been verified with Command Line Tools 27 and Swift 6.4.
  Inspect the active toolchain with these read-only commands:
  ```bash
  xcode-select -p
  swift --version
  xcrun --sdk macosx --show-sdk-path
  ```
  The screen capture dependency builds through Swift Package Manager, so `swift build` must work; the presence of an `xcodebuild` command alone is insufficient. Do not point `DYLD_LIBRARY_PATH` at old Swift back-deployment libraries, which can interfere with Rust and Swift subprocesses.
- **Node.js and npm** (required for GUI builds; verified with Node.js 22 and npm 10)
- Runtime permissions: Screen Recording (System Settings > Privacy & Security) and Accessibility (keyboard/mouse injection)

---

## Quick Start

```bash
# Build
cargo build --release

# Run
cargo run --release --bin macrdp-server

# Connect from any RDP client → your-mac-ip:3389
```

---

## Configuration

Copy `config.example.toml` to `config.toml` and edit as needed:

```toml
# Network
port = 13389

# Authentication
username = "admin"
password = "123456"

# Display
width = 0          # 0 = auto-detect
height = 0
frame_rate = 60
hidpi_scale = 2    # 2x for 4K on Retina

# Encoding
quality = "high_quality"    # low_latency / balanced / high_quality
encoder = "hardware"        # hardware (GPU) / software (CPU)
chroma_mode = "avc420"      # avc420 (compatible) / avc444 (best quality)
bitrate_mbps = 50           # target bitrate (Mbps)

# Logging
log_level = "info"          # trace / debug / info / warn / error
```

Config search order:
1. `./config.toml`
2. `~/.config/macrdp/config.toml`
3. `~/Library/Application Support/macrdp/config.toml`

Generated TLS certificates default to `tls/` inside the selected config directory. When no config file is found, the user config directory is used (`~/Library/Application Support/macrdp` on macOS), rather than the application's launch working directory.

GUI settings are stored separately in `~/.macrdp/config-ui.toml`.

### Remote displays

The Display settings and menu-bar popover offer a remote display selector: follow the primary display, select a display, or show all displays. Saving applies to the active connection and persists the startup default. The original remote keys `Ctrl + Alt + Shift + 1…9` select displays in list order; `Ctrl + Alt + Shift + 0` shows all. Shortcuts change the running selection without overwriting the saved default and are disabled while the mapping editor records input.

All displays are composed into one RDP canvas, preserving their relative positions and gaps. This uses ordinary RDP image transport without requiring a client multi-monitor extension; it does not create separate client windows. Switching preserves the negotiated canvas size and fits the image with letterboxing. New Auto connections calculate size from the selected displays before the existing client resolution negotiation. Multiple displays require additional composition work and bandwidth.

Selections use stable display UUIDs. A disconnected selection falls back to the primary display and is restored when reconnected. Capture and mouse input share the same layout, including negative coordinates for displays left of or above the primary. Switching does not change macOS mirroring, display modes or window positions.

After a single-monitor RDP session authenticates, extended local displays temporarily mirror one desktop before capture starts. Disconnecting or exiting the app restores the login session's display configuration. Switching can briefly blank the displays, change display modes and rearrange windows. The monitor count comes from the layout selected by the client for this connection. Legacy clients that omit the layout use the single-monitor behavior. An existing single desktop or a client declaring multiple monitors keeps its layout. macOS owns the application-scoped temporary configuration. A rejected mirroring request is reported as a connection error.

### Privacy screen

The Display settings and menu-bar popover include a Privacy screen switch, off by default. Set `privacy_screen = true` in CLI configuration. While an authenticated remote connection is active, native windows cover all local displays and are excluded from remote capture. The switch applies immediately. Turning it off, disconnecting, stopping the service, or quitting removes the covers. Display configuration and local keyboard/mouse input remain unchanged.

The separate native helper uses nonactivating windows to preserve foreground focus. If the helper exits unexpectedly or ScreenCaptureKit cannot maintain exclusion, the connection ends and the covers are removed. Privacy mode does not use the CoreGraphics fallback, which cannot exclude individual windows. System recording indicators remain visible. System lock screens, secure interfaces, and screen-recording authorization prompts are outside the ordinary-desktop coverage guarantee.

`scripts/privacy-screen-probe.swift` shares the production window and launch code. `--preflight` reads permission, lock, and display-wake state; the session must be unlocked and all displays awake. `--check-focus` checks focus with transparent windows. `--run` shows markers, briefly covers the displays, and verifies exclusion, exiting within 10 seconds. Existing remote-control sessions can see these test windows, so choose a suitable test window.

```bash
swiftc -parse-as-library crates/macrdp-core/native/PrivacyWindow.swift scripts/privacy-screen-probe.swift -o /tmp/privacy-screen-probe
/tmp/privacy-screen-probe --preflight
/tmp/privacy-screen-probe --check-focus
# Only after agreeing to a brief local-screen cover:
/tmp/privacy-screen-probe --run
```

The probe checks ordinary-desktop exclusion and focus. Native regression tests also briefly cover the displays to check the switch, connection cleanup, and helper exit:

```bash
cargo test -p macrdp-core --lib privacy -- --ignored --test-threads=1
```

Lock screens, Spaces, fullscreen apps, and display hotplug still require scenario-specific acceptance.

### Keyboard mappings

Add, edit, or delete mappings on the main window's Key Mapping page. Click either side to record a key or chord, or use the searchable picker for special keys and modifiers. Release a key to finish, press Escape to cancel, or Tab to leave; switching windows or leaving the page stops recording. Remote source recording captures input before mapping and does not inject it. Saving applies to the current connection without restarting or reconnecting, and saved rules are restored when the app restarts.

Custom rules start empty. Unmatched keys retain the existing map (Ctrl → Control, Alt → Command, Win → Option). Chords match the original remote modifiers exactly and take precedence over single-key rules; single-key rules preserve other held modifiers.

---

## Project Structure

```
crates/
├── macrdp-server/       Main server binary
├── macrdp-capture/      Screen capture
├── macrdp-input/        Keyboard & mouse injection
├── macrdp-encode/       Video encoding
├── ironrdp-server-gfx/  RDP protocol (IronRDP fork)
└── ironrdp-acceptor-patched/
                         RDP connection acceptor
```

---

## Acknowledgments

This project stands on the shoulders of giants. Special thanks to:

- **[IronRDP](https://github.com/Devolutions/IronRDP)** — Pure Rust RDP protocol implementation. macrdp's protocol stack is built on a fork of ironrdp-server with GFX/AVC444 extensions.
- **[FreeRDP](https://github.com/FreeRDP/FreeRDP)** — The reference open-source RDP implementation. Its AVC444 dual-stream encoding approach and YUV444 B-area split algorithm were essential references.
- **[RustDesk](https://github.com/rustdesk/rustdesk)** — Open-source remote desktop software written in Rust. Its architecture for cross-platform screen capture and input injection was a great source of inspiration.

---

## License

This project is licensed under the **GNU General Public License v3.0** — see [LICENSE](LICENSE) for details. Any derivative work must also be distributed under GPLv3.

---

<details>
<summary><b>Keywords</b></summary>

macOS RDP server, Mac remote desktop server, RDP server for Mac, remote desktop protocol macOS, connect to Mac from Windows, connect to Mac from Linux, connect to Mac from Android, Windows Remote Desktop to Mac, mstsc Mac, Mac remote access, Mac screen sharing, remote control Mac, Apple Silicon remote desktop, Rust RDP server, VNC alternative Mac, FreeRDP Mac server, macOS remote desktop, Mac remote desktop solution, RDP for macOS

</details>
