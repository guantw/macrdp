import AppKit

// One helper belongs to one authenticated connection. Its stdin is a lifetime
// pipe: EOF removes every window even if the parent process exits unexpectedly.
@main
@MainActor
struct PrivacyHelper {
    static var windows: [CGDirectDisplayID: PrivacyPanel] = [:]

    static func finish() -> Never {
        for window in windows.values { window.orderOut(nil) }
        windows.removeAll()
        exit(0)
    }

    static func refresh() {
        var current = Set<CGDirectDisplayID>()
        for screen in NSScreen.screens {
            guard let number = screen.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber else { continue }
            let id = number.uint32Value
            current.insert(id)
            if let window = windows[id] {
                window.setFrame(screen.frame, display: true)
            } else {
                windows[id] = PrivacyPanel(frame: screen.frame)
            }
            windows[id]!.orderFrontRegardless()
            windows[id]!.display()
        }
        for id in Set(windows.keys).subtracting(current) {
            windows.removeValue(forKey: id)?.orderOut(nil)
        }
        let ids = windows.keys.sorted()
        let message: [String: Any] = [
            "display_ids": ids,
            "window_ids": ids.map { UInt32(windows[$0]!.windowNumber) },
        ]
        let data = try! JSONSerialization.data(withJSONObject: message, options: [.sortedKeys])
        FileHandle.standardOutput.write(data)
        FileHandle.standardOutput.write(Data([10]))
    }

    static func main() {
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)
        FileHandle.standardInput.readabilityHandler = { input in
            if input.availableData.isEmpty {
                input.readabilityHandler = nil
                DispatchQueue.main.async { finish() }
            }
        }
        let lifecycle = PrivacyApplicationDelegate { lifecycle in
            if CommandLine.arguments.contains("--mirror-desktop") {
                DesktopMirror.start()
            } else {
                lifecycle.onScreensChanged = { refresh() }
                refresh()
            }
        }
        app.delegate = lifecycle
        withExtendedLifetime(lifecycle) { app.run() }
    }
}
