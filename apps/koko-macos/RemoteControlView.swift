import AppKit
import AVFoundation
import SwiftUI

struct RemoteControlView: View {
    @ObservedObject var connection: LocalConnection
    @ViewState private var toolbarHeight = WindowButtonAlignment.defaultHeight
    @AppStorage("forwardPhysicalKeyboard") private var forwardPhysicalKeyboard = true
    @AppStorage(SystemShortcutCapture.settingKey) private var forwardSystemShortcuts = true

    private let keys = [
        ("Esc", "escape"), ("Tab", "tab"), ("回车", "enter"), ("删除", "backspace"),
        ("空格", "space"), ("←", "left"), ("↑", "up"), ("↓", "down"), ("→", "right"),
        ("⌘A", "select_all"), ("⌘C", "copy"), ("⌘V", "paste"), ("⌘Z", "undo"),
    ]

    var body: some View {
        VStack(spacing: 0) {
            toolbar
            ZStack {
                Color(red: 0.08, green: 0.10, blue: 0.14)
                RemoteCanvas(
                    image: connection.remoteFrame,
                    videoSize: connection.remoteVideoSize,
                    videoSurface: connection.videoSurface,
                    display: connection.isViewOnly ? nil : connection.frameDisplayID,
                    acceptsKeyboard: forwardPhysicalKeyboard,
                    capturesSystemShortcuts: forwardPhysicalKeyboard && forwardSystemShortcuts,
                    hidesLocalCursor: includesRemoteCursor,
                    clipboard: { key in Task { await connection.clipboardShortcut(key) } },
                    pointer: connection.queuePointer,
                    resize: connection.setViewportEdge
                )
                if connection.displayedSize == nil {
                    Label(
                        connection.screenNotice?.message ?? "正在等待远端画面…",
                        systemImage: connection.screenNotice == nil ? "display" : "exclamationmark.triangle"
                    )
                    .foregroundStyle(.white.opacity(0.85))
                    .multilineTextAlignment(.center)
                    .padding(24)
                    .allowsHitTesting(false)
                } else if let notice = connection.screenNotice {
                    screenStatus(notice.message, icon: "exclamationmark.triangle")
                } else if connection.frameDisplayID == nil, let screen = connection.selectedDisplay {
                    screenStatus("正在切换到 \(screen.name)", icon: "display")
                }
            }
            .overlay(alignment: .bottomTrailing) {
              VStack(alignment: .trailing, spacing: 0) {
                if !connection.receivedFiles.isEmpty {
                    HStack(spacing: 8) {
                        Label("已收到被控端发来的 \(connection.receivedFiles.count) 项", systemImage: "tray.and.arrow.down")
                        Button("在访达中显示") {
                            NSWorkspace.shared.activateFileViewerSelecting(connection.receivedFiles)
                            connection.dismissReceivedFiles()
                        }
                        Button("关闭", action: connection.dismissReceivedFiles)
                            .buttonStyle(.borderless)
                    }
                    .font(.callout)
                    .padding(8)
                    .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 8))
                    .padding(.horizontal, 10)
                    .padding(.top, 10)
                }
                if let notice = connection.clipboardNotice ?? connection.inputNotice {
                    HStack(spacing: 8) {
                        Label(notice.message, systemImage: connection.clipboardNotice == nil ? "cursorarrow.rays" : "doc.on.clipboard")
                        if connection.clipboardTransferID != nil {
                            Button("取消传输", action: connection.cancelClipboardTransfer)
                                .buttonStyle(.borderless)
                        }
                    }
                    .font(.callout)
                    .padding(8)
                    .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 8))
                    .padding(10)
                }
              }
            }
        }
        .frame(minWidth: 670, idealWidth: 1060, minHeight: 410, idealHeight: 650)
        .ignoresSafeArea(.container, edges: .top)
        .task { await connection.watchRemoteScreen() }
        .sheet(isPresented: $connection.showTextControls) {
            VStack(alignment: .leading, spacing: 12) {
                Text("发送文本").font(.headline)
                HStack {
                    TextField("输入要发送到被控端的文本", text: $connection.remoteText)
                        .textFieldStyle(.roundedBorder)
                    Button("发送") {
                        Task { await connection.sendInput(.init(action: "text", text: connection.remoteText)) }
                    }
                    .disabled(connection.isSendingInput || connection.remoteText.isEmpty || connection.remoteText.utf8.count > 2048)
                    Button("关闭") { connection.showTextControls = false }
                        .keyboardShortcut(.cancelAction)
                }
            }
            .padding(20)
            .frame(width: 460)
        }
    }

    private var includesRemoteCursor: Bool {
        guard connection.remoteVideoSize != nil else { return false }
        if let included = connection.videoInfo?.cursorIncluded { return included }
        // Earlier Windows hosts always included the cursor in these streams.
        return connection.videoInfo?.capture == "Windows.Graphics.Capture"
            || connection.videoInfo?.capture == "DXGI Desktop Duplication"
    }

    private func screenStatus(_ text: String, icon: String) -> some View {
        Label(text, systemImage: icon)
            .font(.callout)
            .padding(.vertical, 6)
            .padding(.horizontal, 10)
            .background(.regularMaterial, in: Capsule())
            .padding(12)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .bottomLeading)
            .allowsHitTesting(false)
    }

    private var toolbar: some View {
        let tabs = HStack(spacing: 4) {
            ForEach(Array(connection.displays.enumerated()), id: \.element.id) { index, display in
                let selected = display.id == connection.selectedDisplay?.id
                Button {
                    connection.selectDisplay(display)
                } label: {
                    Label("\(index + 1) \(display.name)", systemImage: "display")
                        .lineLimit(1)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 4)
                        .foregroundStyle(selected ? Color.accentColor : .secondary)
                        .background(selected ? Color.accentColor.opacity(0.12) : .clear, in: RoundedRectangle(cornerRadius: 6))
                }
                .buttonStyle(.plain)
                .help("\(display.name) · \(display.width) × \(display.height)")
                .accessibilityAddTraits(selected ? .isSelected : [])
            }
        }
        return HStack(spacing: 9) {
            Text(connection.session.flatMap { connection.deviceNames[$0.hostID] }
                 ?? (connection.remoteHostName.isEmpty ? "远程 Mac" : connection.remoteHostName))
                .font(.subheadline.weight(.semibold))
                .lineLimit(1)
                .truncationMode(.middle)
                .frame(maxWidth: 184, alignment: .leading)
                .fixedSize(horizontal: true, vertical: false)
                .allowsHitTesting(false)
            Divider().frame(height: 18)
            ViewThatFits(in: .horizontal) {
                tabs.fixedSize(horizontal: true, vertical: false)
                ScrollView(.horizontal, showsIndicators: false) {
                    tabs
                }
            }
            displayControls
            audioControls
            networkControls
            Spacer(minLength: 0)
            switch connection.remoteAgentControl {
            case "active":
                Label("Agent 正在操作", systemImage: "sparkles")
                    .font(.caption)
                    .foregroundStyle(.orange)
                    .fixedSize()
                    .help("你在画面上的键鼠操作会让 Agent 暂停")
            case "awaiting_approval":
                Label("Agent 等被控端确认高危操作", systemImage: "exclamationmark.shield")
                    .font(.caption)
                    .foregroundStyle(.red)
                    .fixedSize()
            case "awaiting_human":
                Label("Agent 请求被控端协助", systemImage: "hand.raised")
                    .font(.caption)
                    .foregroundStyle(.blue)
                    .fixedSize()
            case "paused":
                Label("Agent 已暂停", systemImage: "pause.circle")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize()
            default:
                EmptyView()
            }
            if connection.isViewOnly {
                Label("观看模式", systemImage: "eye")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize()
            }
            controlCenter.fixedSize()
        }
        .padding(.leading, WindowButtonAlignment.leadingInset)
        .padding(.trailing, 12)
        .frame(height: toolbarHeight)
        .background(WindowButtonAlignment(height: $toolbarHeight))
        .background(.regularMaterial)
    }

    private var displayControls: some View {
        Button { connection.showDisplayControls.toggle() } label: {
            Image(systemName: "plus")
        }
        .buttonStyle(.borderless)
        .accessibilityLabel("显示器列表")
        .help("管理显示器")
        .popover(isPresented: $connection.showDisplayControls, arrowEdge: .bottom) {
            VStack(alignment: .leading, spacing: 8) {
                Text("可用显示器").font(.headline)
                ForEach(connection.displays) { display in
                    choice(display.name, selected: display.id == connection.selectedDisplay?.id) {
                        connection.selectDisplay(display)
                        connection.showDisplayControls = false
                    }
                }
                Divider()
                Button("重新检测显示器") {
                    connection.refreshDisplays()
                }
            }
            .padding(14)
            .frame(width: 236)
            .background(Color(nsColor: .windowBackgroundColor))
        }
    }

    private var audioControls: some View {
        let icon = !connection.isRemoteAudioEnabled || connection.isAudioMuted || connection.hostAudioVolume == 0
            ? "speaker.slash"
            : connection.hostAudioVolume < 50 ? "speaker.wave.1" : "speaker.wave.2"
        return Button { connection.showAudioControls.toggle() } label: {
            Image(systemName: icon)
                .foregroundStyle(connection.isAudioMuted ? Color.orange : Color.primary)
        }
        .buttonStyle(.borderless)
        .accessibilityLabel("声音控制")
        .help("声音与静音")
        .popover(isPresented: $connection.showAudioControls, arrowEdge: .bottom) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    Text("远程声音").font(.headline)
                    Spacer()
                    Button {
                        connection.isAudioMuted.toggle()
                    } label: {
                        Label(connection.isAudioMuted ? "取消静音" : "本机静音",
                              systemImage: connection.isAudioMuted ? "speaker.slash.fill" : "speaker.wave.2")
                            .font(.caption.weight(.medium))
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                }
                VStack(alignment: .leading, spacing: 4) {
                    HStack {
                        Text("被控端音量")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Spacer()
                        Text("\(connection.hostAudioVolume)%")
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                    Slider(
                        value: Binding(
                            get: { Double(connection.hostAudioVolume) },
                            set: { connection.setHostAudioVolume(Int($0.rounded())) }
                        ),
                        in: 0...100
                    )
                }
                Toggle("接收被控端声音", isOn: $connection.isRemoteAudioEnabled)
                    .toggleStyle(.switch)
                    .controlSize(.small)
                if connection.hostAudioMuted {
                    Text("被控端当前处于系统静音状态。")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            .padding(14)
            .frame(width: 248)
            .background(Color(nsColor: .windowBackgroundColor))
        }
    }

    private static func bitrateText(_ kilobits: Double) -> String {
        kilobits >= 1000 ? String(format: "%.1f Mbps", kilobits / 1000) : String(format: "%.0f Kbps", kilobits)
    }

    /// Round trips are reported in whole milliseconds, so a local link reads 0.
    private static func latencyText(_ milliseconds: Int) -> String {
        milliseconds < 1 ? "<1 ms" : "\(milliseconds) ms"
    }

    private var networkControls: some View {
        let rtt = connection.networkStats?.rttMS
        return Button { connection.showNetworkStats.toggle() } label: {
            Label(rtt.map(Self.latencyText) ?? "网络", systemImage: "waveform.path")
                .font(.caption.monospacedDigit())
                .foregroundStyle(rtt.map { $0 < 100 ? Color.green : Color.orange } ?? .secondary)
                .fixedSize()
        }
        .buttonStyle(.borderless)
        .accessibilityLabel("会话网络状态")
        .help("查看延迟与画面传输")
        .popover(isPresented: $connection.showNetworkStats, arrowEdge: .bottom) {
            VStack(alignment: .leading, spacing: 10) {
                let stats = connection.networkStats
                let info = connection.videoInfo
                Text("会话网络").font(.headline)
                networkRow("网络延迟", rtt.map(Self.latencyText) ?? "—")
                networkRow(stats?.isVideo == true ? "首帧耗时" : "帧请求耗时", stats.map { "\($0.frameMS) ms" } ?? "—")
                networkRow("接收帧率", stats?.framesPerSecond.map { String(format: "%.1f fps", $0) } ?? "—")
                networkRow("码率", stats?.kilobitsPerSecond.map(Self.bitrateText) ?? "—")
                networkRow("目标码率", info?.targetBitrate.map { Self.bitrateText(Double($0) / 1000) } ?? "—")
                networkRow("分辨率", connection.remoteVideoSize.map { "\(Int($0.width)) × \(Int($0.height))" } ?? "—")
                Divider()
                networkRow("加密通道", stats?.direct.map { $0 ? "UDP 直连 · QUIC" : "QUIC 中继" } ?? "—")
                networkRow("被控端地址", connection.session?.address ?? "—")
                Divider()
                networkRow("编码格式", info.map { [$0.codec, $0.chroma].compactMap { $0 }.joined(separator: " · ") }
                    .flatMap { $0.isEmpty ? nil : $0 } ?? "—")
                networkRow("编解码器", info.map { info in
                    let encode = info.hardwareEncode.map { $0 ? "硬编" : "软编" } ?? "—"
                    let decode = info.hardwareDecode.map { $0 ? "硬解" : "软解" } ?? "—"
                    return "\(encode) / \(decode)"
                } ?? "—")
                networkRow("采集方式", info?.capture.map { $0 == "ScreenCaptureKit" ? "SCK" : $0 } ?? "—")
                networkRow("渲染", stats?.isVideo == true ? "Metal 直出" : "—")
                networkRow("本机刷新率", (NSApp.keyWindow?.screen ?? NSScreen.main).map { "\($0.maximumFramesPerSecond) Hz" } ?? "—")
            }
            .padding(16)
            .frame(width: 274)
            .background(Color(nsColor: .windowBackgroundColor))
        }
    }

    private func networkRow(_ label: String, _ value: String) -> some View {
        HStack {
            Text(label).foregroundStyle(.secondary)
            Spacer()
            Text(value).monospacedDigit().textSelection(.enabled)
        }
        .font(.callout)
    }

    private var controlCenter: some View {
        Button { connection.showControlCenter.toggle() } label: {
            Label("控制中心", systemImage: "slider.horizontal.3")
        }
        .buttonStyle(.borderless)
        .popover(isPresented: $connection.showControlCenter, arrowEdge: .bottom) {
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Text("画面设置").font(.headline)
                    Spacer()
                    if let size = connection.displayedSize {
                        Text("\(Int(size.width)) × \(Int(size.height))")
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                }
                if let display = connection.selectedDisplay {
                    // Presets cannot exceed the remote screen; say which screen and how big it is.
                    Text("被控屏幕：\(display.name) · \(display.width) × \(display.height)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Text("传输分辨率").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                ForEach(FrameResolution.allCases) { resolution in
                    choice(resolution.title(for: connection.selectedDisplay), selected: resolution == connection.frameResolution) {
                        connection.frameResolution = resolution
                    }
                }
                Divider()
                Text("画质").font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                ForEach(FrameQuality.allCases) { quality in
                    choice(quality.title, selected: quality == connection.frameQuality) {
                        connection.frameQuality = quality
                    }
                }
                Divider()
                Picker("目标帧率", selection: $connection.targetFPS) {
                    ForEach(LocalConnection.frameRates, id: \.self) { fps in
                        Text("\(fps) FPS").tag(fps)
                    }
                }
                .pickerStyle(.menu)
                .disabled(!connection.supportsVideo)
                Divider()
                HStack {
                    Menu("快捷键") {
                        ForEach(keys.indices, id: \.self) { index in
                            Button(keys[index].0) {
                                let key = keys[index].1
                                Task {
                                    if ["copy", "paste"].contains(key) { await connection.clipboardShortcut(key) }
                                    else { await connection.sendInput(.init(action: "key", key: key)) }
                                }
                            }
                        }
                        Divider()
                        Button("切换输入法（⌃空格 / Caps Lock）") { connection.switchRemoteInputSource() }
                    }
                    .fixedSize()
                    .disabled(connection.isViewOnly)
                    Button("发送文本") {
                        connection.showControlCenter = false
                        connection.showTextControls = true
                    }
                    .disabled(connection.isViewOnly)
                    Button("全屏") {
                        connection.showControlCenter = false
                        NSApp.keyWindow?.toggleFullScreen(nil)
                    }
                    Spacer()
                    Button("结束", role: .destructive) { connection.disconnect() }
                }
                if let ip = connection.session?.address.split(separator: ":").first,
                   let url = URL(string: "vnc://\(ip)"),
                   let app = NSWorkspace.shared.urlForApplication(withBundleIdentifier: "com.apple.ScreenSharing") {
                    Button("在 macOS 屏幕共享中打开") {
                        connection.showControlCenter = false
                        NSWorkspace.shared.open(
                            [url], withApplicationAt: app, configuration: NSWorkspace.OpenConfiguration(), completionHandler: nil
                        )
                    }
                    .help("被控 Mac 已开启系统屏幕共享时，可在系统应用中用允许访问的账户登录。")
                }
            }
            .padding(14)
            .frame(width: 312)
            .background(Color(nsColor: .windowBackgroundColor))
        }
    }

    private func choice(_ title: String, selected: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack {
                Text(title)
                Spacer(minLength: 12)
                if selected { Image(systemName: "checkmark").foregroundStyle(Color.accentColor) }
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
            .background(selected ? Color.accentColor.opacity(0.1) : .clear, in: RoundedRectangle(cornerRadius: 5))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

private struct RemoteCanvas: NSViewRepresentable {
    let image: NSImage?
    let videoSize: CGSize?
    let videoSurface: VideoSurface
    let display: UInt32?
    let acceptsKeyboard: Bool
    let capturesSystemShortcuts: Bool
    let hidesLocalCursor: Bool
    let clipboard: (String) -> Void
    let pointer: (RemotePointerEvent, UInt32) -> Void
    let resize: (Int) -> Void

    func makeNSView(context: Context) -> CanvasView {
        let canvas = CanvasView()
        canvas.onClipboard = clipboard
        canvas.onPointer = pointer
        canvas.onResize = resize
        canvas.wantsLayer = true
        canvas.layer?.addSublayer(videoSurface.layer)
        canvas.videoSurface = videoSurface
        return canvas
    }

    func updateNSView(_ view: CanvasView, context: Context) {
        view.displayID = display
        view.acceptsKeyboard = acceptsKeyboard
        view.capturesSystemShortcuts = capturesSystemShortcuts
        view.hidesLocalCursor = hidesLocalCursor
        view.videoSize = videoSize
        view.image = image
        view.needsDisplay = true
    }
}

@MainActor
private final class CanvasView: NSView {
    var image: NSImage? {
        didSet { if image?.size != oldValue?.size { window?.invalidateCursorRects(for: self) } }
    }
    var videoSurface: VideoSurface?
    var acceptsKeyboard = true {
        didSet { if acceptsKeyboard != oldValue { updateShortcutCapture() } }
    }
    var capturesSystemShortcuts = true {
        didSet { if capturesSystemShortcuts != oldValue { updateShortcutCapture() } }
    }
    private let shortcutCapture = SystemShortcutCapture()
    private static let transparentCursor = NSCursor(
        image: NSImage(size: NSSize(width: 16, height: 16), flipped: false) { _ in true },
        hotSpot: .zero
    )
    var hidesLocalCursor = false {
        didSet { if hidesLocalCursor != oldValue { window?.invalidateCursorRects(for: self) } }
    }
    var videoSize: CGSize? {
        didSet {
            if videoSize != oldValue {
                videoSurface?.layer.isHidden = videoSize == nil
                needsLayout = true
                window?.invalidateCursorRects(for: self)
            }
        }
    }
    var displayID: UInt32? {
        didSet {
            if oldValue != displayID {
                pressed.removeAll()
                pressedKeys.removeAll()
                updateShortcutCapture()
                window?.invalidateCursorRects(for: self)
            }
        }
    }
    var onClipboard: ((String) -> Void)?
    var onPointer: ((RemotePointerEvent, UInt32) -> Void)?
    var onResize: ((Int) -> Void)?
    private var pressed = Set<RemoteMouseButton>()
    private var pressedKeys = Set<UInt16>()
    private var tracking: NSTrackingArea?
    private var keyUpMonitor: Any?
    private var lastCapsLock: TimeInterval = 0

    override var isFlipped: Bool { true }
    override var acceptsFirstResponder: Bool { true }

    private var imageRect: CGRect {
        guard let size = videoSize ?? image?.size, size.width > 0, size.height > 0 else { return .zero }
        let scale = min(bounds.width / size.width, bounds.height / size.height)
        let width = size.width * scale
        let height = size.height * scale
        return CGRect(x: bounds.midX - width / 2, y: bounds.midY - height / 2, width: width, height: height)
    }

    override func draw(_ dirtyRect: NSRect) {
        if videoSize == nil {
            image?.draw(in: imageRect, from: .zero, operation: .sourceOver, fraction: 1, respectFlipped: true, hints: nil)
        }
    }

    override func resetCursorRects() {
        super.resetCursorRects()
        guard hidesLocalCursor, displayID != nil, window?.isKeyWindow == true else { return }
        let content = imageRect.intersection(visibleRect)
        if !content.isEmpty { addCursorRect(content, cursor: Self.transparentCursor) }
    }

    override func layout() {
        super.layout()
        window?.invalidateCursorRects(for: self)
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        videoSurface?.layer.frame = bounds
        CATransaction.commit()
        videoSurface?.resize(to: bounds.size, scale: window?.backingScaleFactor ?? 2)
        let pixels = convertToBacking(bounds).size
        let fitted = imageRect
        guard fitted.width > 0 && fitted.height > 0 else {
            onResize?(Int(max(pixels.width, pixels.height)))
            return
        }
        let imagePixels = convertToBacking(fitted).size
        onResize?(Int(max(imagePixels.width, imagePixels.height)))
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        needsLayout = true
    }

    override func viewWillMove(toWindow newWindow: NSWindow?) {
        super.viewWillMove(toWindow: newWindow)
        if newWindow == nil {
            shortcutCapture.stop()
            if let keyUpMonitor {
                NSEvent.removeMonitor(keyUpMonitor)
                self.keyUpMonitor = nil
            }
        }
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window != nil, keyUpMonitor == nil {
            // AppKit never delivers the key-up of a Command shortcut to the view, which left the
            // remote key held down; a local monitor still sees it.
            keyUpMonitor = NSEvent.addLocalMonitorForEvents(matching: .keyUp) { [weak self] event in
                if let self, event.window === self.window, self.window?.firstResponder === self,
                   event.modifierFlags.contains(.command) {
                    _ = self.forwardKey(event, down: false)
                }
                return event
            }
        }
        NotificationCenter.default.removeObserver(self, name: NSWindow.didResignKeyNotification, object: nil)
        NotificationCenter.default.removeObserver(self, name: NSWindow.didBecomeKeyNotification, object: nil)
        if let window {
            window.acceptsMouseMovedEvents = true
            NotificationCenter.default.addObserver(
                self, selector: #selector(windowResigned), name: NSWindow.didResignKeyNotification, object: window
            )
            NotificationCenter.default.addObserver(
                self, selector: #selector(windowBecameKey), name: NSWindow.didBecomeKeyNotification, object: window
            )
        }
        updateShortcutCapture()
    }

    @objc private func windowBecameKey() {
        window?.invalidateCursorRects(for: self)
        updateShortcutCapture()
    }

    @objc private func windowResigned() {
        window?.invalidateCursorRects(for: self)
        // Clicking any other window, panel or app gives this Mac its keyboard back.
        shortcutCapture.stop()
        guard !pressed.isEmpty || !pressedKeys.isEmpty, let displayID else { return }
        pressed.removeAll()
        pressedKeys.removeAll()
        onPointer?(.init(kind: .release), displayID)
    }

    override func becomeFirstResponder() -> Bool {
        let became = super.becomeFirstResponder()
        // The window reports the new first responder only after this returns.
        DispatchQueue.main.async { [weak self] in self?.updateShortcutCapture() }
        return became
    }

    override func resignFirstResponder() -> Bool {
        windowResigned()
        return super.resignFirstResponder()
    }

    /// System shortcuts go to the remote Mac only while the remote picture has keyboard focus.
    private func updateShortcutCapture() {
        let wanted = acceptsKeyboard && capturesSystemShortcuts && displayID != nil
            && window?.isKeyWindow == true && window?.firstResponder === self
        guard wanted else { return shortcutCapture.stop() }
        shortcutCapture.handler = { [weak self] event in self?.captured(event) ?? false }
        shortcutCapture.start()
    }

    /// Handles a key taken before macOS could act on it. ⌘Q and ⌘W stay on this Mac so the
    /// window can always be closed and KoKo quit.
    private func captured(_ event: NSEvent) -> Bool {
        switch event.type {
        case .flagsChanged:
            flagsChanged(with: event)
            return true
        case .keyDown, .keyUp:
            if event.modifierFlags.contains(.command),
               ["q", "w"].contains(event.charactersIgnoringModifiers?.lowercased() ?? "") {
                return false
            }
            return forwardKey(event, down: event.type == .keyDown)
        default:
            return false
        }
    }

    override func keyDown(with event: NSEvent) {
        if !forwardKey(event, down: true) { super.keyDown(with: event) }
    }

    override func keyUp(with event: NSEvent) {
        if !forwardKey(event, down: false) { super.keyUp(with: event) }
    }

    /// Device-dependent bits of `NSEvent.modifierFlags`, so releasing one Shift while the other is
    /// still held is seen as a release.
    private static let modifierMasks: [UInt16: UInt] = [
        56: 0x02, 60: 0x04, // left, right Shift
        59: 0x01, 62: 0x2000, // left, right Control
        58: 0x20, 61: 0x40, // left, right Option
        55: 0x08, 54: 0x10, // left, right Command
    ]

    override func flagsChanged(with event: NSEvent) {
        guard acceptsKeyboard, let displayID else { return super.flagsChanged(with: event) }
        let code = event.keyCode
        let flags = UInt8(truncatingIfNeeded: event.modifierFlags.rawValue >> 16) & 0xbe
        if code == 57 {
            // Caps Lock switches the input source on the remote Mac, as it does on a Chinese Mac by
            // default. Some setups report a press twice, so a second report right after is ignored.
            guard event.timestamp - lastCapsLock > 0.3 else { return }
            lastCapsLock = event.timestamp
            onPointer?(.init(kind: .keyDown, code: code, flags: flags, repeat: false), displayID)
            onPointer?(.init(kind: .keyUp, code: code, flags: flags), displayID)
            return
        }
        guard let mask = Self.modifierMasks[code] else { return super.flagsChanged(with: event) }
        let down = event.modifierFlags.rawValue & mask != 0
        if down {
            guard pressedKeys.insert(code).inserted else { return }
        } else {
            guard pressedKeys.remove(code) != nil else { return }
            if !event.modifierFlags.contains(.command) {
                // Key-ups lost while Command was down are sent now, before Command itself is released.
                for key in pressedKeys where Self.modifierMasks[key] == nil {
                    pressedKeys.remove(key)
                    onPointer?(.init(kind: .keyUp, code: key, flags: flags), displayID)
                }
            }
        }
        onPointer?(.init(kind: down ? .keyDown : .keyUp, code: code, flags: flags, repeat: down ? false : nil), displayID)
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        guard window?.firstResponder === self, event.type == .keyDown,
              event.modifierFlags.contains(.command) else { return super.performKeyEquivalent(with: event) }
        if ["q", "w"].contains(event.charactersIgnoringModifiers?.lowercased() ?? "") {
            return super.performKeyEquivalent(with: event)
        }
        return forwardKey(event, down: true) || super.performKeyEquivalent(with: event)
    }

    private func forwardKey(_ event: NSEvent, down: Bool) -> Bool {
        guard acceptsKeyboard, let displayID, event.keyCode < 128 else { return false }
        let modifiers = event.modifierFlags.intersection([.command, .option, .control, .shift])
        if down, modifiers == .command, let character = event.charactersIgnoringModifiers?.lowercased(),
           character == "c" || character == "v" {
            if !event.isARepeat { onClipboard?(character == "c" ? "copy" : "paste") }
            return true
        }
        let code = event.keyCode
        if down { pressedKeys.insert(code) } else if pressedKeys.remove(code) == nil { return false }
        let flags = UInt8(truncatingIfNeeded: event.modifierFlags.rawValue >> 16) & 0xbf
        onPointer?(.init(kind: down ? .keyDown : .keyUp, code: code, flags: flags, repeat: down ? event.isARepeat : nil), displayID)
        return true
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        if let tracking { removeTrackingArea(tracking) }
        let area = NSTrackingArea(
            rect: .zero, options: [.inVisibleRect, .activeInKeyWindow, .mouseMoved, .mouseEnteredAndExited],
            owner: self, userInfo: nil
        )
        addTrackingArea(area)
        tracking = area
    }

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override func mouseEntered(with event: NSEvent) { handle(event, kind: .move) }
    override func mouseMoved(with event: NSEvent) { handle(event, kind: .move) }
    override func mouseDown(with event: NSEvent) { handle(event, kind: .down) }
    override func mouseUp(with event: NSEvent) { handle(event, kind: .up) }
    override func mouseDragged(with event: NSEvent) { handle(event, kind: .move) }
    override func rightMouseDown(with event: NSEvent) { handle(event, kind: .down) }
    override func rightMouseUp(with event: NSEvent) { handle(event, kind: .up) }
    override func rightMouseDragged(with event: NSEvent) { handle(event, kind: .move) }
    override func otherMouseDown(with event: NSEvent) { handle(event, kind: .down) }
    override func otherMouseUp(with event: NSEvent) { handle(event, kind: .up) }
    override func otherMouseDragged(with event: NSEvent) { handle(event, kind: .move) }
    override func scrollWheel(with event: NSEvent) {
        if window?.isKeyWindow == true { handle(event, kind: .scroll) }
    }

    private func handle(_ event: NSEvent, kind: RemotePointerEvent.Kind) {
        guard let displayID else { return }
        let button: RemoteMouseButton? = switch event.buttonNumber {
        case 0: .left
        case 1: .right
        case 2: .middle
        case 3: .back
        case 4: .forward
        default: nil
        }
        if kind == .up {
            guard let button, pressed.remove(button) != nil else { return }
        }

        let rect = imageRect
        guard rect.width > 0, rect.height > 0 else {
            if kind == .up { onPointer?(.init(kind: .release), displayID) }
            return
        }
        let point = convert(event.locationInWindow, from: nil)
        guard rect.contains(point) || kind == .up || (kind == .move && !pressed.isEmpty) else { return }

        var action = RemotePointerEvent(
            kind: kind,
            x: min(9999, max(0, Int((point.x - rect.minX) / rect.width * 10_000))),
            y: min(9999, max(0, Int((point.y - rect.minY) / rect.height * 10_000)))
        )
        switch kind {
        case .down:
            guard let button else { return }
            window?.makeFirstResponder(self)
            pressed.insert(button)
            action.button = button
            action.clicks = min(3, max(1, event.clickCount))
        case .up:
            action.button = button
        case .scroll:
            let scale = event.hasPreciseScrollingDeltas ? 1.0 : 12.0
            action.dx = Int(Int16(clamping: Int((event.scrollingDeltaX * scale).rounded(.awayFromZero))))
            action.dy = Int(Int16(clamping: Int((event.scrollingDeltaY * scale).rounded(.awayFromZero))))
            if action.dx == 0 && action.dy == 0 { return }
        default:
            break
        }
        onPointer?(action, displayID)
    }
}
