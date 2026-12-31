# MacRDP

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](https://www.gnu.org/licenses/gpl-3.0)
[![Rust](https://img.shields.io/badge/Rust-stable-orange.svg)](https://www.rust-lang.org/)
[![macOS](https://img.shields.io/badge/macOS-14%2B-black.svg)](https://www.apple.com/macos/)
![Apple Silicon](https://img.shields.io/badge/Apple%20Silicon-Supported-green.svg)

[中文](README.md) · English · [Download and install](#download-and-install) · [Quick start](#quick-start) · [User guide](#user-guide) · [Troubleshooting](#troubleshooting)

**Control your Mac with Windows Remote Desktop Connection.** MacRDP is a native RDP server for macOS that lets you access the current desktop from an RDP client. Closing the main window leaves the service running. Manage connections from the menu bar.

> **Maintenance status (LTS)**: Starting with `v1.2.0`, MacRDP enters long-term maintenance mode, focusing on bug fixes and compatibility with newer macOS releases with no major new features currently planned. Planned core functionality is complete; while staying compatible with standard RDP clients such as Windows `mstsc`, further improvements are constrained by the standard RDP protocol and macOS capture APIs. MacRDP is best suited for native RDP clients on LAN or low-loss networks.

<p align="center">
  <img src="docs/images/dashboard-en.png" width="76%" alt="Dashboard with service status, bitrate and encoding charts, frame rate and active connections">
  <img src="docs/images/menu-bar-en.png" width="23%" alt="Menu bar panel with session metrics, display selection, privacy screen and service controls">
</p>

*Dashboard and menu bar panel. The screenshots use sample connection details and performance data.*

## Features

- **Video** — VideoToolbox hardware encoding, H.264, AVC420 and AVC444 with adjustable resolution, frame rate and bitrate. Available modes depend on the client.
- **Network** — Automatically select TCP or reliable UDP for graphics. Compare estimated video bandwidth, demand and actual bitrate on the dashboard.
- **Displays and privacy** — Switch displays, view the entire desktop or black out local displays during a session.
- **Input and clipboard** — Remap keys and shortcuts. Copy text, screenshots and files in both directions.
- **Audio** — Listen to Mac audio on the client and use the client's microphone for dictation or calls on the Mac.
- **Service controls** — English and Chinese UI (follows system language by default), launch at login, start silently, restart the service remotely or lock the screen on disconnect. See network quality and frame rate in the menu bar, and connections and traffic on the dashboard.
- **Authentication** — NLA/CredSSP authentication and automatic TLS certificate generation on first use.

## Download and install

The DMG supports **Apple Silicon Macs (M series) running macOS 14 Sonoma or later**. No development tools are required.

1. Download `macrdp-<version>-arm64.dmg` and `SHA256SUMS` from the same stable [GitHub release](https://github.com/guantw/macrdp/releases). Run `shasum -a 256 -c SHA256SUMS` in the folder containing both files and check for `OK`. If no DMG is available, you can [build from source](#build-from-source).
2. Open the DMG, drag `macrdp.app` to Applications and open it from there.
3. The app is ad hoc signed and has not been notarized by Apple. If macOS cannot verify the developer, check the source and checksum first. If you trust the download, follow [Apple’s instructions](https://support.apple.com/en-us/102445) to select **Open Anyway** under System Settings → Privacy & Security.
4. Open Permissions in MacRDP. Grant **Screen Recording** to share the desktop and **Accessibility** to control the keyboard and mouse. Quit and reopen the app if macOS prompts you.

> **Make sure you have local access to the Mac before upgrading.** Replacing the app may invalidate its permissions and interrupt remote video or input. See [Troubleshooting](#troubleshooting).

## Quick start

1. **Set the credentials on the Mac.** In Settings → Security, check the username (`macrdp` by default) and choose a strong, dedicated password. MacRDP credentials are independent of your macOS account.
2. **Start the service.** On the Dashboard, click Start. Check for Running and the listening port (`3389` by default). Find the Mac’s current IP address in its network settings.
3. **Connect from Windows.** Press `Win + R`, enter `mstsc` and press Enter. In **Computer**, enter the Mac’s address, for example `192.168.1.20:3389`. Click **Connect** and enter the credentials from step 1.

For the first connection, try both computers on the same local network. Other RDP clients use the same address and credentials.

## User guide

### Graphics transport and network status

Open **Settings → Network → Graphics transport**. Leave **Auto** selected for most connections. Changing modes requires an RDP service restart, which disconnects the current session.

| Mode | When to use it |
| --- | --- |
| Auto | Start on TCP and switch graphics to reliable UDP when the client and path measurements support it. |
| TCP only | Use a TCP-only forwarder or troubleshoot UDP connectivity. |
| Prefer UDP | Try UDP first for graphics on a compatible connection. TCP remains available if UDP setup fails. |

Port forwarding requires TCP. To use UDP, your forwarder must also carry UDP on the same port number. Audio stays on TCP. If an active UDP path fails, the client needs to reconnect to resume graphics over TCP. Reconnect manually if your client does not retry automatically.

Click the menu bar signal icon and expand the network row for details. **Current bitrate** tracks screen activity and can be very low on a quiet desktop. **Available bandwidth** is an estimate. “Last estimate” marks an earlier measurement from the same session.

### Windows Remote Desktop settings

In Remote Desktop Connection, open **Show Options → Local Resources** to configure the keyboard, remote audio and clipboard. You can also edit a saved `.rdp` file. Add or replace the lines you need, save the file and reconnect.

```ini
audiomode:i:0
audiocapturemode:i:1
redirectclipboard:i:1
keyboardhook:i:1
```

| Property | Effect of the value above |
| --- | --- |
| `audiomode` | Play Mac audio on Windows. |
| `audiocapturemode` | Forward the Windows recording device to the Mac. |
| `redirectclipboard` | Share the clipboard between both computers. |
| `keyboardhook` | Send Windows shortcuts, including `Alt + Tab`, to the remote session when it has focus. Use `keyboardhook:i:2` to forward them only in full screen. |

See [Microsoft’s RDP property reference](https://learn.microsoft.com/en-us/azure/virtual-desktop/rdp-properties) for more options.

### Keyboard mappings

| Windows keyboard | Default Mac key | Example |
| --- | --- | --- |
| Ctrl | Control ⌃ | Hold Ctrl and left-click to open a context menu |
| Alt | Command ⌘ | `Alt + C` to copy, `Alt + V` to paste |
| Win (shown as Meta) | Option ⌥ | `Win + ←` to move the cursor one word to the left |

In Key mappings, record the source and destination or click Choose key to find special keys. For example, map `Ctrl + C` to `Command + C` to copy the way you do on Windows.

Release the keys to finish recording or press Esc to cancel. Saved mappings apply immediately to the current connection. Shortcuts match the original client modifiers exactly and take priority over single-key rules. Unmatched keys keep their default mappings.

### Audio and microphone

To **hear Mac audio**, choose **Play on this computer** in the client. Compatible clients can use ADPCM for 48 kHz stereo playback to reduce bandwidth. Others use PCM. To use the Windows microphone for dictation on your Mac, complete these steps as well.

1. **Install the virtual microphone on the Mac once.** In Finder, right-click `macrdp.app`, choose **Show Package Contents** and open `Contents/Resources`. Select `macrdpMicrophone.driver` and press `Command + C`. Press `Command + Shift + G`, go to `/Library/Audio/Plug-Ins/HAL/` and press `Command + V`. Installation requires administrator access and affects all users of this Mac. Restart the Mac as described in [Apple’s audio driver guide](https://developer.apple.com/documentation/coreaudio/creating-an-audio-server-driver-plug-in).
2. **Enable recording on Windows.** Check the input device, then choose **Local Resources → Remote audio → Settings → Record from this computer** or set `audiocapturemode:i:1`. Reconnect.
3. **Check the input on the Mac.** The `macrdp Microphone` device appears once audio arrives from the client. MacRDP tries to make it the default input. If your app uses a specific microphone, select the virtual device in that app. On disconnect, MacRDP tries to restore the previous input if the virtual device is still the default.

### Clipboard and files

With clipboard redirection enabled, copy and paste text and images in either direction. To transfer files, copy them in File Explorer or Finder and paste them into a folder on the other computer. The default limit is 100 MiB per file.

### Multiple displays

In Settings → Display or the menu bar panel, use Remote display to follow the primary display, choose a specific display or view all displays. The selection applies immediately and is saved. If a selected display disconnects, MacRDP falls back to the primary display until it returns.

- Use `Ctrl + Alt + Shift + 1…9` to select a display by list position or `Ctrl + Alt + Shift + 0` to see all displays. These shortcuts use the original client keys and leave the saved selection unchanged.
- All displays share one remote canvas arranged as on the Mac. Switching keeps the negotiated canvas size, so the image may have black bars.
- If the client reports one monitor or omits its layout, extended displays on the Mac temporarily mirror a single desktop. Displays may flicker and windows may move. Disconnecting or quitting restores the previous display layout. To keep an extended desktop, use a client configured to report multiple monitors.

### Privacy screen

Turn on Privacy screen under Settings → Display or in the menu bar panel. After authentication, the local displays go black while the remote desktop remains visible. Turning the switch off, disconnecting, stopping the service or quitting the app removes the covers.

Privacy Screen is off by default. Local input remains active. The covers may not hide the lock screen, secure interfaces or permission prompts. Recording indicators may remain visible. If capture can no longer exclude the covers, MacRDP ends the connection and removes them.

### Everyday controls

- **Change the language.** MacRDP follows the macOS language by default. Select English or Simplified Chinese in Settings → General → Language. The change applies immediately and keeps your RDP session connected.
- **Connect after login.** In Settings → General, enable both launch at login and start RDP service on launch. Silent start controls only whether the main window opens.
- **Restart the service.** Click Restart on the dashboard or in the menu bar panel. The session ends and you can reconnect once the service starts. If the password is blank, restarting generates a new temporary password. Set a persistent password before restarting remotely.
- **On disconnect.** Under Settings → Security, keep the current state, restore the previous state, turn off the displays, lock the screen or both lock and turn off the displays.
- **Monitor performance.** During a session the menu bar shows network quality followed by the actual frame rate. Four green bars mean good, two yellow bars mean fair and one red bar means poor. Open the panel for frame acknowledgment time, bitrate, encoding time, network round-trip time and traffic.
- **Check for updates.** In About, click Check for updates. If a newer release is available, follow the link to GitHub to download it.

## Troubleshooting

**Permissions are enabled after an upgrade, but video or input still fails.**

Work locally on the Mac. Check Screen Recording for missing video and Accessibility for keyboard or mouse issues. macOS may still list a previous copy of the app.

1. Reopen the app first if prompted. If permission is still missing, click Open System Settings for the affected item in MacRDP → Permissions.
2. If the switch is on but access still fails, select the old `macrdp` entry and click **−**. Drag the running app from the floating panel into the list or add it with **+**.
3. Turn on the switch. MacRDP checks for access automatically.

**Can’t connect or sign in after a restart?**

Check the dashboard for Running, then verify the Mac’s IP address, port and MacRDP username. Restarting invalidates a temporary password. Launch at login and Silent Start alone do not start the RDP service.

**Windows intercepts a shortcut.**

Focus the remote window and check `keyboardhook` and [keyboard mappings](#keyboard-mappings). For example, `Ctrl + Alt` sends Control + Command to the Mac by default.

**The remote microphone is missing.**

Check that the [virtual microphone is installed](#audio-and-microphone), Windows allows Remote Desktop to use the microphone and recording redirection is enabled. Reconnect and check System Settings → Sound → Input on the Mac. The device disappears when the session ends.

## Build from source

Run the commands from the repository root. Install stable Rust and either Apple Command Line Tools or Xcode with the macOS SDK, Clang, Swift 5.9+ and Swift Package Manager. The GUI also requires Node.js and npm. Release builds use Node.js 22.

```bash
npm --prefix macrdp-ui ci
LIBRARY_PATH="$(dirname "$(xcrun --find swiftc)")/../lib/swift/macosx:$(xcrun --sdk macosx --show-sdk-path)/usr/lib/swift" \
  CARGO_PROFILE_RELEASE_OPT_LEVEL=3 \
  npm --prefix macrdp-ui run tauri -- build --ci --bundles app,dmg -- --locked
```

By default, the app and DMG are in `macrdp-ui/src-tauri/target/release/bundle/`. If you set `CARGO_TARGET_DIR`, look under `release/bundle/` there. Building does not install the app or driver. See the [release workflow](.github/workflows/release.yml) for packaging and verification, and the [privacy screen test guide](docs/privacy-screen.md#english) for native checks.

**Repeated local installs.** Keep the original signing certificate and private key. The build command above honors an explicit `APPLE_SIGNING_IDENTITY`. Otherwise it selects the local `macrdp-dev` identity if exactly one is available. Public releases still use ad hoc signing, which may require granting permissions again after an update.

With the same build environment, `npm --prefix macrdp-ui run tauri:install` builds and installs `/Applications/macrdp.app`. The installer rejects ad hoc signatures and checks that each app satisfies the other's signing requirement before replacing the installed copy. Dragging a replacement into Applications bypasses this check. Quit and reopen the app to run the update. Quitting disconnects active sessions.

## CLI configuration

The command-line server and GUI run independently. The GUI stores settings in `~/.macrdp/config-ui.toml`. To use the CLI, create `config.toml` and make sure the port is available.

```toml
port = 3389
transport = "auto"  # auto, tcp or prefer_udp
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

- The example uses 4K. Set `resolution = "auto"` for automatic sizing. You can also set `encoder` to `"hardware"` or `"software"`.
- With credentials omitted, the CLI prints temporary credentials in the terminal. To reuse credentials, set both `username` and `password` and protect the configuration file.
- Without `--config`, the CLI searches `./config.toml`, `~/.config/macrdp/config.toml` and `~/Library/Application Support/macrdp/config.toml` in that order. Generated TLS files go in `tls/` under the selected configuration directory. If no configuration exists, the last directory is used.

## Project structure

```text
macrdp-ui/                          Tauri app and React interface
crates/
├── macrdp-server/                  Command-line entry point
├── macrdp-core/                    Service lifecycle and sessions
├── macrdp-capture/                 Screen capture
├── macrdp-encode/                  Video encoding
├── macrdp-input/                   Keyboard, mouse and key mappings
├── macrdp-audio/                   Audio redirection and virtual microphone driver
├── macrdp-clipboard/               Clipboard and file transfer
├── ironrdp-server-gfx/             RDP server and graphics transport
└── ironrdp-rdpeudp/                Reliable UDP transport and path feedback
```

## Acknowledgments

This project stands on the shoulders of giants. Special thanks to:

- **[IronRDP](https://github.com/Devolutions/IronRDP)** — Pure Rust RDP protocol implementation. macrdp's protocol stack is built on a fork of ironrdp-server with GFX/AVC444 extensions.
- **[FreeRDP](https://github.com/FreeRDP/FreeRDP)** — The reference open-source RDP implementation. Its AVC444 dual-stream encoding approach and YUV444 B-area split algorithm were essential references.
- **[RustDesk](https://github.com/rustdesk/rustdesk)** — Open-source remote desktop software written in Rust. Its architecture for cross-platform screen capture and input injection was a great source of inspiration.

## License

MacRDP is licensed under the [GNU General Public License v3.0](LICENSE).
