import AppKit
import IOKit.ps
import IOKit.pwr_mgt
import ServiceManagement

/// Opens KoKo when the person logs in, through macOS Login Items.
enum LaunchAtLogin {
    static var isEnabled: Bool { SMAppService.mainApp.status == .enabled }
    /// macOS registered KoKo but waits for the person to allow it in System Settings.
    static var needsApproval: Bool { SMAppService.mainApp.status == .requiresApproval }

    static func set(_ enabled: Bool) throws {
        if enabled {
            try SMAppService.mainApp.register()
        } else {
            try SMAppService.mainApp.unregister()
        }
    }
}

/// Keeps the Mac from sleeping when idle, so it stays reachable, also while the screen is locked.
/// The screen may still turn off, and closing the lid still sleeps the Mac: macOS only keeps a
/// closed Mac awake on power with an external display. On battery the Mac may sleep between
/// sessions unless the person allows otherwise; a running remote session always keeps it awake.
@MainActor
final class KeepAwake {
    enum Mode: String, CaseIterable, Identifiable {
        case never, sharing, always
        var id: Self { self }
        var title: String {
            switch self {
            case .never: "永不"
            case .sharing: "开启远程协助时"
            case .always: "始终"
            }
        }
    }

    static let key = "keepAwake"
    static let batteryKey = "keepAwakeOnBattery"
    static let shared = KeepAwake()
    private var assertion = IOPMAssertionID(0)
    private var powerSource: CFRunLoopSource?
    var hosting = false { didSet { refresh() } }
    /// A person or agent is using this Mac remotely.
    var inSession = false { didSet { refresh() } }

    static var mode: Mode {
        Mode(rawValue: UserDefaults.standard.string(forKey: key) ?? "") ?? .sharing
    }

    private static var onBattery: Bool {
        guard let info = IOPSCopyPowerSourcesInfo()?.takeRetainedValue(),
              let type = IOPSGetProvidingPowerSourceType(info)?.takeUnretainedValue() else { return false }
        return type as String == kIOPMBatteryPowerKey
    }

    func refresh() {
        let mode = Self.mode
        let onBatteryAllowed = inSession || UserDefaults.standard.bool(forKey: Self.batteryKey) || !Self.onBattery
        let wanted = (mode == .always || (mode == .sharing && hosting)) && onBatteryAllowed
        if wanted, assertion == 0 {
            IOPMAssertionCreateWithName(kIOPMAssertPreventUserIdleSystemSleep as CFString,
                                        IOPMAssertionLevel(kIOPMAssertionLevelOn),
                                        "KoKo 保持唤醒以便远程访问" as CFString, &assertion)
        } else if !wanted, assertion != 0 {
            IOPMAssertionRelease(assertion)
            assertion = 0
        }
        if mode != .never, powerSource == nil,
           let source = IOPSNotificationCreateRunLoopSource({ _ in
               MainActor.assumeIsolated { KeepAwake.shared.refresh() }
           }, nil)?.takeRetainedValue() {
            CFRunLoopAddSource(CFRunLoopGetMain(), source, .defaultMode)
            powerSource = source
        }
    }
}

/// Locks this Mac's screen when a remote session ends, as a person leaving their desk would.
/// Locking is not sleep: KoKo, its daemon and the network stay up, so the Mac stays reachable.
@MainActor
enum ScreenLock {
    static let key = "lockAfterRemoteSession"

    static var isEnabled: Bool { UserDefaults.standard.object(forKey: key) as? Bool ?? true }

    /// macOS has no public call that locks the screen. `SACLockScreenImmediate` in the private
    /// login framework locks at once. If a macOS update removes it, KoKo presses the system Lock Screen shortcut, ⌃⌘Q, instead; a host
    /// already has the Accessibility permission that needs.
    static func lock() {
        typealias LockScreen = @convention(c) () -> Int32
        if let framework = dlopen("/System/Library/PrivateFrameworks/login.framework/Versions/Current/login", RTLD_LAZY),
           let symbol = dlsym(framework, "SACLockScreenImmediate") {
            _ = unsafeBitCast(symbol, to: LockScreen.self)()
        } else {
            try? postLockScreenShortcut()
        }
    }
}

/// What closing the last KoKo window does.
enum CloseAction: String, CaseIterable, Identifiable {
    case menuBar, quit
    var id: Self { self }
    static let key = "closeAction"

    var title: String {
        switch self {
        case .menuBar: "隐藏到菜单栏"
        case .quit: "退出 KoKo"
        }
    }

    static var current: CloseAction {
        CloseAction(rawValue: UserDefaults.standard.string(forKey: key) ?? "") ?? .menuBar
    }

    /// Hides the Dock icon once no KoKo window is open, and brings it back with the next window.
    @MainActor
    static func observeWindows() {
        let center = NotificationCenter.default
        center.addObserver(forName: NSWindow.willCloseNotification, object: nil, queue: .main) { _ in
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard current == .menuBar, !hasOpenWindow else { return }
                    NSApp.setActivationPolicy(.accessory)
                }
            }
        }
        center.addObserver(forName: NSWindow.didBecomeKeyNotification, object: nil, queue: .main) { _ in
            MainActor.assumeIsolated {
                guard let window = NSApp.keyWindow, window.styleMask.contains(.titled),
                      NSApp.activationPolicy() != .regular else { return }
                NSApp.setActivationPolicy(.regular)
            }
        }
    }

    @MainActor
    private static var hasOpenWindow: Bool {
        NSApp.windows.contains { $0.isVisible && $0.styleMask.contains(.titled) }
    }
}
