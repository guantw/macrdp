import CoreGraphics
import Foundation

enum DesktopMirror {
    private static let queue = DispatchQueue(label: "macrdp.desktop-mirror")
    // Accessed only on queue. Mirroring changes the active display list; only
    // changes to the online list identify a physical disconnect/reconnect.
    private static var onlineDisplays = Set<CGDirectDisplayID>()

    static func start() {
        let result = CGDisplayRegisterReconfigurationCallback({ _, flags, _ in
            if !flags.contains(.beginConfigurationFlag) { DesktopMirror.refresh() }
        }, nil)
        guard result == .success else {
            report(error: "Cannot observe display reconnection (\(result.rawValue))")
            return
        }
        refresh(initial: true)
    }

    private static func refresh(initial: Bool = false) {
        var count: UInt32 = 0
        var result = CGGetOnlineDisplayList(0, nil, &count)
        var displays = [CGDirectDisplayID](repeating: 0, count: Int(count))
        if result == .success && count > 0 {
            result = CGGetOnlineDisplayList(count, &displays, &count)
        }
        guard result == .success else {
            report(error: "Cannot enumerate displays (\(result.rawValue))")
            return
        }
        // Snapshot in the callback, before a later reconnection can replace it.
        // Apply on a serial worker: CoreGraphics forbids reconfiguration inside
        // this callback, and AppKit must remain able to process screen events.
        let connected = Array(displays.prefix(Int(count)))
        queue.async {
            let online = Set(connected)
            let added = !online.subtracting(onlineDisplays).isEmpty
            onlineDisplays = online
            if initial || added { apply(to: connected) }
        }
    }

    private static func apply(to displays: [CGDirectDisplayID]) {
        let main = CGMainDisplayID()
        let separate = displays.filter { $0 != main && CGDisplayMirrorsDisplay($0) != main }
        guard !separate.isEmpty else {
            report(error: nil)
            return
        }

        var configuration: CGDisplayConfigRef?
        var result = CGBeginDisplayConfiguration(&configuration)
        guard result == .success else {
            report(error: "Cannot begin display mirroring (\(result.rawValue))")
            return
        }
        for display in separate {
            result = CGConfigureDisplayMirrorOfDisplay(configuration, display, main)
            if result != .success {
                CGCancelDisplayConfiguration(configuration)
                report(error: "Cannot mirror display (\(result.rawValue))")
                return
            }
        }
        // The OS restores the login session's layout when this connection-owned
        // helper exits, including EOF after a crash of the RDP process.
        result = CGCompleteDisplayConfiguration(configuration, .forAppOnly)
        guard result == .success else {
            report(error: "Cannot apply display mirroring (\(result.rawValue))")
            return
        }
        let primary = CGMainDisplayID()
        guard displays.allSatisfy({ $0 == primary || CGDisplayMirrorsDisplay($0) == primary }) else {
            report(error: "macOS did not apply a single mirrored desktop")
            return
        }
        report(error: nil, changed: true)
    }

    static func report(error: String?, changed: Bool = false) {
        let message: [String: Any] = ["error": error as Any? ?? NSNull(), "changed": changed]
        let data = try! JSONSerialization.data(withJSONObject: message)
        FileHandle.standardOutput.write(data)
        FileHandle.standardOutput.write(Data([10]))
    }
}
