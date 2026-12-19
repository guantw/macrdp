# 隐私屏测试 · Privacy screen tests

## 中文

在仓库根目录编译探针。它复用正式版的窗口和启动代码。先解锁 Mac，唤醒所有显示器。`--preflight` 只读检查权限、锁屏和显示器状态，`--check-focus` 使用透明窗口检查前台焦点。

**`--run` 和原生回归测试都会短暂遮黑本机屏幕。** 现有远程连接可能看到测试窗口，请安排好测试时机。`--run` 显示标记并验证远程采集能否排除遮罩，最多 10 秒自动退出。回归测试覆盖开关、连接清理和辅助进程退出。锁屏、空间切换、全屏应用和显示器插拔仍需单独验证。

## English

Build the probe from the repository root. It uses the same window and launch code as the app. Unlock the Mac and wake all displays. `--preflight` reads permissions, lock state and display status. `--check-focus` uses transparent windows to check that the foreground app retains focus.

**Both `--run` and the native tests briefly black out local displays.** Remote users may see test windows. Run them only when this is acceptable. The probe displays markers, checks that capture excludes the covers and exits within ten seconds. Native tests cover toggling, session cleanup and helper exit. Test the lock screen, Spaces, full-screen apps and display hot-plugging separately.

## 命令 · Commands

```bash
swiftc -parse-as-library crates/macrdp-core/native/PrivacyWindow.swift scripts/privacy-screen-probe.swift -o /tmp/privacy-screen-probe
/tmp/privacy-screen-probe --preflight
/tmp/privacy-screen-probe --check-focus
```

以下命令会短暂遮黑屏幕。The commands below briefly cover the displays.

```bash
/tmp/privacy-screen-probe --run
cargo test -p macrdp-core --lib privacy -- --ignored --test-threads=1
```
