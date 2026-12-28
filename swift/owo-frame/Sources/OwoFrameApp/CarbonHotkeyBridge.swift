import Carbon.HIToolbox
import Foundation
import OwoFrameCore

/// Injectable hotkey source seam so Tier 5 parity tests can trigger global hotkeys headlessly.
public protocol FrameHotkeySource: Sendable {
    var isRegistered: Bool { get }
    var hasConflict: Bool { get }
    @discardableResult
    func register(handler: @escaping @Sendable (SnapZone) -> Void) -> Bool
    func unregister()
}

/// Zero-permission global hotkey bridge using Carbon `RegisterEventHotKey` + `InstallEventHandler`.
///
/// Registers `⌃⌥←`, `⌃⌥→`, `⌃⌥↑`, `⌃⌥↓`, `⌃⌥↩` with `kEventHotKeyExclusive`.
/// If `-9878` (`eventHotKeyExistsErr`, e.g. Rectangle Pro still running) is returned, sets
/// `hasConflict = true` so the status bar alerts the user cleanly instead of silently double-snapping.
public final class CarbonHotkeyBridge: FrameHotkeySource, @unchecked Sendable {
    private static let signature: OSType = 0x4F46_524D // 'OFRM'
    private static let modifiers: UInt32 = UInt32(controlKey | optionKey)

    private static let bindings: [(id: UInt32, keyCode: UInt32, zone: SnapZone)] = [
        (1, UInt32(kVK_LeftArrow), .left),
        (2, UInt32(kVK_RightArrow), .right),
        (3, UInt32(kVK_UpArrow), .top),
        (4, UInt32(kVK_DownArrow), .bottom),
        (5, UInt32(kVK_Return), .maximize),
    ]

    private let lock = NSLock()
    private var eventHandlerRef: EventHandlerRef?
    private var hotKeyRefs: [EventHotKeyRef] = []
    private var handler: (@Sendable (SnapZone) -> Void)?
    private var _isRegistered = false
    private var _hasConflict = false

    public init() {}

    deinit {
        unregister()
    }

    public var isRegistered: Bool {
        lock.withLock { _isRegistered }
    }

    public var hasConflict: Bool {
        lock.withLock { _hasConflict }
    }

    @discardableResult
    public func register(handler: @escaping @Sendable (SnapZone) -> Void) -> Bool {
        runOnMainIfNeeded {
            self.registerOnMain(handler: handler)
        }
    }

    public func unregister() {
        let hasActiveHandles: Bool = lock.withLock {
            !hotKeyRefs.isEmpty || eventHandlerRef != nil || handler != nil || _isRegistered || _hasConflict
        }
        guard hasActiveHandles else { return }
        runOnMainIfNeeded {
            self.unregisterOnMain()
        }
    }

    private func runOnMainIfNeeded<T: Sendable>(_ work: @Sendable () -> T) -> T {
        if Thread.isMainThread {
            return work()
        }
        return DispatchQueue.main.sync(execute: work)
    }

    private func registerOnMain(handler: @escaping @Sendable (SnapZone) -> Void) -> Bool {
        unregisterOnMain()

        var eventSpec = EventTypeSpec(
            eventClass: OSType(kEventClassKeyboard),
            eventKind: UInt32(kEventHotKeyPressed)
        )
        var installedHandler: EventHandlerRef?
        let selfPtr = Unmanaged.passUnretained(self).toOpaque()
        let installStatus = InstallEventHandler(
            GetApplicationEventTarget(),
            { _, event, userData -> OSStatus in
                guard let event, let userData else { return noErr }
                var hotKeyID = EventHotKeyID()
                let status = GetEventParameter(
                    event,
                    EventParamName(kEventParamDirectObject),
                    EventParamType(typeEventHotKeyID),
                    nil,
                    MemoryLayout<EventHotKeyID>.size,
                    nil,
                    &hotKeyID
                )
                guard status == noErr, hotKeyID.signature == CarbonHotkeyBridge.signature else {
                    return noErr
                }
                let bridge = Unmanaged<CarbonHotkeyBridge>.fromOpaque(userData).takeUnretainedValue()
                bridge.dispatch(hotKeyID: hotKeyID.id)
                return noErr
            },
            1,
            &eventSpec,
            selfPtr,
            &installedHandler
        )
        guard installStatus == noErr else {
            return false
        }

        var refs: [EventHotKeyRef] = []
        var sawConflict = false

        for binding in Self.bindings {
            var ref: EventHotKeyRef?
            let hotKeyID = EventHotKeyID(signature: Self.signature, id: binding.id)
            let status = RegisterEventHotKey(
                binding.keyCode,
                Self.modifiers,
                hotKeyID,
                GetApplicationEventTarget(),
                OptionBits(kEventHotKeyExclusive),
                &ref
            )
            if status == noErr, let ref {
                refs.append(ref)
            } else if status == OSStatus(eventHotKeyExistsErr) {
                sawConflict = true
            }
        }

        lock.withLock {
            self.eventHandlerRef = installedHandler
            self.hotKeyRefs = refs
            self.handler = handler
            self._isRegistered = !refs.isEmpty
            self._hasConflict = sawConflict
        }
        return !refs.isEmpty && !sawConflict
    }

    private func unregisterOnMain() {
        let (refs, eventHandler): ([EventHotKeyRef], EventHandlerRef?) = lock.withLock {
            let r = hotKeyRefs
            let e = eventHandlerRef
            hotKeyRefs = []
            eventHandlerRef = nil
            handler = nil
            _isRegistered = false
            _hasConflict = false
            return (r, e)
        }
        for ref in refs {
            UnregisterEventHotKey(ref)
        }
        if let eventHandler {
            RemoveEventHandler(eventHandler)
        }
    }

    private func dispatch(hotKeyID: UInt32) {
        guard let zone = Self.bindings.first(where: { $0.id == hotKeyID })?.zone else {
            return
        }
        let cb = lock.withLock { handler }
        cb?(zone)
    }
}
