// Standalone privacy-window probe. Does not start macrdp or change display configuration.
// Compile: swiftc -parse-as-library crates/macrdp-core/native/PrivacyWindow.swift scripts/privacy-screen-probe.swift -o /tmp/privacy-screen-probe
// --preflight is read-only. --check-focus uses transparent, mouse-ignoring panels.
// --run briefly covers all screens. Both checks exit within 10 seconds.
import AppKit
import ScreenCaptureKit

@main
@MainActor
struct PrivacyScreenProbe {
    static var markers: [PrivacyPanel] = []
    static var covers: [PrivacyPanel] = []

    static func finish(_ code: Int32) -> Never {
        for window in markers + covers { window.orderOut(nil) }
        fflush(stdout)
        exit(code)
    }

    static func main() {
        let permitted = CGPreflightScreenCaptureAccess()
        let screens = NSScreen.screens
        let session = CGSessionCopyCurrentDictionary() as? [String: Any]
        let locked = session?["CGSSessionScreenIsLocked"] as? Bool ?? false
        let displayIDs = screens.compactMap {
            ($0.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.uint32Value
        }
        let awake = displayIDs.filter { CGDisplayIsAsleep($0) == 0 && CGDisplayIsActive($0) != 0 }.count
        print("screen_recording_granted=\(permitted) displays=\(screens.count) awake_displays=\(awake) session_locked=\(locked)")
        if CommandLine.arguments.contains("--preflight") { return }
        let checkFocus = CommandLine.arguments.contains("--check-focus")
        guard checkFocus || CommandLine.arguments.contains("--run") else {
            print("Use --preflight, --check-focus for transparent panels, or --run only after agreeing to a brief full-screen cover.")
            return
        }
        guard checkFocus || permitted else {
            print("Capture access is unavailable. No permission request or window was opened.")
            return
        }

        guard !locked, !screens.isEmpty, awake == screens.count else {
            print("INCONCLUSIVE: unlock the local session and wake all displays before this ordinary-desktop probe; no windows were opened")
            finish(2)
        }

        let foreground = NSWorkspace.shared.frontmostApplication?.processIdentifier
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)
        // Independent of SCK completion: never leave a screen covered by a stalled capture.
        DispatchQueue.main.asyncAfter(deadline: .now() + 10) {
            print("FAIL: probe exceeded the 10-second limit")
            finish(2)
        }

        let lifecycle = PrivacyApplicationDelegate { lifecycle in
            Task { @MainActor in
                do {
                    // Some input methods put their candidate panel just below the cursor.
                    let candidateLevel = NSWindow.Level(rawValue: Int(CGWindowLevelForKey(.cursorWindow)) - 1)
                    for screen in screens {
                        // A known green patch proves that excluded capture sees behind the cover.
                        let marker = PrivacyPanel(frame: NSRect(x: screen.frame.midX - 100,
                            y: screen.frame.midY - 100, width: 200, height: 200),
                            color: NSColor(srgbRed: 0, green: 1, blue: 0, alpha: 1),
                            level: candidateLevel, transparent: checkFocus)
                        marker.sharingType = .readOnly
                        marker.orderFrontRegardless()
                        marker.display()
                        markers.append(marker)
                        covers.append(PrivacyPanel(frame: screen.frame, transparent: checkFocus))
                    }
                    try await Task.sleep(for: .milliseconds(300))
                    if !checkFocus {
                        let baseline = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
                        guard Set(baseline.displays.map(\.displayID)) == Set(displayIDs) else {
                            print("INCONCLUSIVE: SCK does not expose all local displays; no cover was shown")
                            finish(2)
                        }
                        for display in baseline.displays {
                            let config = SCStreamConfiguration()
                            config.width = 640
                            config.height = max(1, Int(640 * Double(display.height) / Double(display.width)))
                            config.scalesToFit = true
                            config.showsCursor = false
                            let image = try await SCScreenshotManager.captureImage(
                                contentFilter: SCContentFilter(display: display, excludingWindows: []), configuration: config)
                            let green = countGreenPixels(image)
                            print("display=\(display.displayID) baseline_green=\(green)/64")
                            guard green >= 60 else {
                                print("INCONCLUSIVE: the marker was not visible before covering; no cover was shown")
                                finish(2)
                            }
                        }
                    }
                    for cover in covers {
                        cover.orderFrontRegardless()
                        cover.display()
                    }
                    // The candidate panel can come to the front after privacy starts.
                    for marker in markers { marker.orderFrontRegardless() }
                    try await Task.sleep(for: .milliseconds(300))
                    let listed = CGWindowListCopyWindowInfo(.optionOnScreenOnly, kCGNullWindowID) as? [[String: Any]]
                    let frontToBack = listed?.compactMap { $0[kCGWindowNumber as String] as? Int } ?? []
                    for (cover, marker) in zip(covers, markers) {
                        guard let front = frontToBack.firstIndex(of: cover.windowNumber),
                              let back = frontToBack.firstIndex(of: marker.windowNumber), front < back else {
                            print("FAIL: expected the privacy cover above the candidate panel")
                            finish(1)
                        }
                    }
                    print("covered_candidate_panels=\(markers.count)")
                    var success = true
                    if !checkFocus {
                        // A capture can omit the cover. Check the visible AppKit windows directly.
                        for (screen, cover) in zip(screens, covers) {
                            guard cover.isVisible, cover.frame == screen.frame, cover.isOpaque,
                                  cover.alphaValue == 1, cover.backgroundColor == .black,
                                  cover.sharingType == .none else {
                                print("FAIL: expected a visible black, screenshot-excluded cover for each display")
                                finish(1)
                            }
                        }
                        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
                        let overlayIDs = Set(covers.map { CGWindowID($0.windowNumber) })
                        let excludedWindows = content.windows.filter { overlayIDs.contains($0.windowID) }
                        guard excludedWindows.count == overlayIDs.count else {
                            print("FAIL: not all covering windows were discoverable by SCK")
                            finish(1)
                        }
                        for display in content.displays {
                            let config = SCStreamConfiguration()
                            config.width = 640
                            config.height = max(1, Int(640 * Double(display.height) / Double(display.width)))
                            config.scalesToFit = true
                            config.showsCursor = false
                            let excluded = try await SCScreenshotManager.captureImage(
                                contentFilter: SCContentFilter(display: display, excludingWindows: excludedWindows), configuration: config)
                            let green = countGreenPixels(excluded)
                            let passed = green >= 60
                            print("display=\(display.displayID) excluded_green=\(green)/64 passed=\(passed)")
                            success = success && passed
                        }
                    }
                    let focusUnchanged = foreground == NSWorkspace.shared.frontmostApplication?.processIdentifier
                    print("foreground_unchanged=\(focusUnchanged) probe_became_active=\(lifecycle.becameActive)")
                    if checkFocus {
                        print("transparent_panels=\((markers + covers).allSatisfy { $0.alphaValue == 0 && $0.ignoresMouseEvents })")
                    } else {
                        print("This checks ordinary-desktop exclusion only; it does not prove lock-screen, Spaces, hotplug or remote-input behavior.")
                    }
                    finish(success && focusUnchanged && !lifecycle.becameActive ? 0 : 1)
                } catch {
                    print("FAIL: \(error)")
                    finish(1)
                }
            }
        }
        app.delegate = lifecycle
        // Retain the weak AppKit delegate through the event loop.
        withExtendedLifetime(lifecycle) { app.run() }
    }

    static func countGreenPixels(_ image: CGImage) -> Int {
        // Convert from the image's color space before reading channels. AppKit's
        // colorAt can reinterpret display-profile values as calibrated RGB.
        guard let patch = image.cropping(to: CGRect(x: image.width / 2 - 4,
            y: image.height / 2 - 4, width: 8, height: 8)),
            let colorSpace = CGColorSpace(name: CGColorSpace.sRGB),
            let context = CGContext(data: nil, width: 8, height: 8, bitsPerComponent: 8,
                bytesPerRow: 32, space: colorSpace,
                bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue) else { return 0 }
        context.draw(patch, in: CGRect(x: 0, y: 0, width: 8, height: 8))
        let pixels = context.data!.assumingMemoryBound(to: UInt8.self)
        var count = 0
        for offset in stride(from: 0, to: 256, by: 4) {
            let red = Double(pixels[offset]) / 255
            let g = Double(pixels[offset + 1]) / 255
            let blue = Double(pixels[offset + 2]) / 255
            if g > 0.8 && red < 0.15 && blue < 0.15 { count += 1 }
        }
        return count
    }
}
