import AppKit

@MainActor
final class PrivacyPanel: NSPanel {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }

    // Input method panels can sit above the screen saver, just below the cursor.
    init(frame: NSRect, color: NSColor = .black,
         level: NSWindow.Level = .init(rawValue: Int(CGWindowLevelForKey(.maximumWindow))),
         transparent: Bool = false) {
        super.init(contentRect: frame, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
        isReleasedWhenClosed = false
        hidesOnDeactivate = false
        backgroundColor = color
        // Keep the physical cover out of captures that honor window sharing.
        sharingType = .none
        isOpaque = true
        hasShadow = false
        ignoresMouseEvents = true
        // AppKit's default panel animation briefly shrinks the cover away from
        // the display edges. Privacy must cover the requested frame immediately.
        animationBehavior = .none
        alphaValue = transparent ? 0 : 1
        self.level = level
        collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary]
    }
}

@MainActor
final class PrivacyApplicationDelegate: NSObject, NSApplicationDelegate {
    let onLaunch: (PrivacyApplicationDelegate) -> Void
    var onScreensChanged: (() -> Void)?
    var becameActive = false

    init(onLaunch: @escaping (PrivacyApplicationDelegate) -> Void) { self.onLaunch = onLaunch }

    func applicationDidFinishLaunching(_ notification: Notification) {
        // Windows must not be ordered during AppKit's launch-time activation.
        DispatchQueue.main.async {
            NSApplication.shared.setActivationPolicy(.accessory)
            self.onLaunch(self)
        }
    }

    func applicationDidBecomeActive(_ notification: Notification) { becameActive = true }
    func applicationDidChangeScreenParameters(_ notification: Notification) { onScreensChanged?() }
}
