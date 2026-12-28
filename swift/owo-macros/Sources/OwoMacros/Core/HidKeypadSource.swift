import CoreFoundation
import Foundation
import IOKit
import IOKit.hid

/// Metadata describing an attached external USB HID keypad/keyboard (e.g. Wooting UwU).
public struct HidDeviceInfo: Codable, Sendable, Equatable, Hashable {
    /// Wooting USB Vendor ID (`0x31E3`).
    public static let wootingVendorId: UInt16 = 0x31E3
    /// Known Wooting UwU Product IDs (`0x1500` UwU, `0x1510` and `0x1512` UwU RGB).
    public static let wootingUwUProductIds: Set<UInt16> = [0x1500, 0x1510, 0x1512]

    public let vendorId: UInt16
    public let productId: UInt16
    public let productName: String
    public let manufacturer: String?
    public let locationId: UInt32?
    public let isWootingUwU: Bool
    public let seized: Bool

    enum CodingKeys: String, CodingKey {
        case vendorId = "vendor_id"
        case productId = "product_id"
        case productName = "product_name"
        case manufacturer
        case locationId = "location_id"
        case isWootingUwU = "is_wooting_uwu"
        case seized
    }

    public init(
        vendorId: UInt16,
        productId: UInt16,
        productName: String,
        manufacturer: String? = nil,
        locationId: UInt32? = nil,
        isWootingUwU: Bool? = nil,
        seized: Bool = false
    ) {
        self.vendorId = vendorId
        self.productId = productId
        self.productName = productName
        self.manufacturer = manufacturer
        self.locationId = locationId
        self.isWootingUwU = isWootingUwU ?? Self.isWootingProduct(vendorId: vendorId, productId: productId)
        self.seized = seized
    }

    /// Recognizes Wooting UwU (`0x31E3:0x1500`, `0x31E3:0x1510`) and any `VID 0x31E3` Wooting product.
    public static func isWootingProduct(vendorId: UInt16, productId: UInt16) -> Bool {
        vendorId == wootingVendorId
    }

    /// Compact display badge used on keybind chips (`"UwU"` for Wooting UwU, else product name).
    public var shortDisplayName: String {
        if isWootingUwU && (Self.wootingUwUProductIds.contains(productId) || productName.lowercased().contains("uwu")) {
            return "UwU"
        }
        return KeyCodeMap.shortDeviceBadge(productName)
    }

    public func withSeized(_ seized: Bool) -> HidDeviceInfo {
        HidDeviceInfo(
            vendorId: vendorId,
            productId: productId,
            productName: productName,
            manufacturer: manufacturer,
            locationId: locationId,
            isWootingUwU: isWootingUwU,
            seized: seized
        )
    }
}

/// Errors raised when initializing the `IOHIDManager` USB HID keypad adapter.
public enum HidKeypadError: Error, Sendable, Equatable, CustomStringConvertible {
    case inputMonitoringPermissionDenied
    case hidManagerOpenFailed(Int32)

    public var description: String {
        switch self {
        case .inputMonitoringPermissionDenied:
            return "INPUT_MONITORING_DENIED: macOS Input Monitoring permission is required for USB HID keypads (fail-closed)"
        case .hidManagerOpenFailed(let status):
            return "HID_OPEN_FAILED: IOHIDManagerOpen failed with IOReturn \(status)"
        }
    }
}

/// Injectable seam for external USB HID keypads (Wooting UwU + any USB HID keypad) so tests run
/// deterministically without physical USB hardware or Input Monitoring TCC permissions.
public protocol HidKeypadSource: AnyObject, Sendable {
    func connectedDevices() -> [HidDeviceInfo]
    func setSeizeWootingUwU(_ seize: Bool)
    func start(
        onEvent: @escaping @Sendable (UnifiedInputEvent) -> Void,
        onDevicesChanged: @escaping @Sendable ([HidDeviceInfo]) -> Void
    ) throws
    func stop()
}

/// Optional TCC probe surface for HID sources that still expose injectable trust in tests.
public protocol MacroInputMonitoringProbe: AnyObject {
    func isInputMonitoringTrusted() -> Bool
    func inputMonitoringAccessStatus() -> MacroPermissionStatus
    func requestInputMonitoringAccess() -> Bool
}

public extension MacroInputMonitoringProbe {
    func inputMonitoringAccessStatus() -> MacroPermissionStatus {
        isInputMonitoringTrusted() ? .granted : .denied
    }

    func requestInputMonitoringAccess() -> Bool {
        isInputMonitoringTrusted()
    }
}

/// Production macOS `IOHIDManager` keypad listener with automatic Wooting UwU (`0x31E3`) recognition,
/// hotplug tracking, optional exclusive seize (`kIOHIDOptionsTypeSeizeDevice`), and clean TCC fallback.
public final class IOHIDManagerKeypadSource: HidKeypadSource, MacroInputMonitoringProbe, @unchecked Sendable {
    public typealias TrustChecker = @Sendable () -> Bool
    public typealias AccessStatusChecker = @Sendable () -> MacroPermissionStatus
    public typealias AccessRequester = @Sendable () -> Bool

    private final class CallbackBox: @unchecked Sendable {
        let clock: MacroClock
        let onEvent: @Sendable (UnifiedInputEvent) -> Void
        let onDevicesChanged: @Sendable ([HidDeviceInfo]) -> Void
        let lock = NSLock()
        var seizeWootingUwU: Bool
        /// Tracks attached matching `IOHIDDevice` pointers (`ObjectIdentifier`) -> `(device, info)`.
        var devices: [ObjectIdentifier: (IOHIDDevice, HidDeviceInfo)] = [:]

        init(
            clock: MacroClock,
            seizeWootingUwU: Bool,
            onEvent: @escaping @Sendable (UnifiedInputEvent) -> Void,
            onDevicesChanged: @escaping @Sendable ([HidDeviceInfo]) -> Void
        ) {
            self.clock = clock
            self.seizeWootingUwU = seizeWootingUwU
            self.onEvent = onEvent
            self.onDevicesChanged = onDevicesChanged
        }

        func snapshotDevices() -> [HidDeviceInfo] {
            lock.lock()
            let list = devices.values.map(\.1)
            lock.unlock()
            return list.sorted { lhs, rhs in
                if lhs.isWootingUwU != rhs.isWootingUwU { return lhs.isWootingUwU }
                if lhs.vendorId != rhs.vendorId { return lhs.vendorId < rhs.vendorId }
                if lhs.productId != rhs.productId { return lhs.productId < rhs.productId }
                return (lhs.locationId ?? 0) < (rhs.locationId ?? 0)
            }
        }

        func attach(device: IOHIDDevice) {
            guard let info = IOHIDManagerKeypadSource.extractExternalDeviceInfo(device) else {
                return
            }
            let key = ObjectIdentifier(device)
            lock.lock()
            let shouldSeize = seizeWootingUwU && info.isWootingUwU
            lock.unlock()

            var finalInfo = info
            if shouldSeize {
                let rc = IOHIDDeviceOpen(device, IOOptionBits(kIOHIDOptionsTypeSeizeDevice))
                if rc == kIOReturnSuccess {
                    finalInfo = info.withSeized(true)
                }
            }

            lock.lock()
            devices[key] = (device, finalInfo)
            lock.unlock()
            onDevicesChanged(snapshotDevices())
        }

        func detach(device: IOHIDDevice) {
            let key = ObjectIdentifier(device)
            lock.lock()
            let removed = devices.removeValue(forKey: key)
            lock.unlock()
            if let (dev, info) = removed {
                if info.seized {
                    _ = IOHIDDeviceClose(dev, IOOptionBits(kIOHIDOptionsTypeNone))
                }
                onDevicesChanged(snapshotDevices())
            }
        }

        func updateSeize(_ newSeize: Bool) {
            lock.lock()
            if seizeWootingUwU == newSeize {
                lock.unlock()
                return
            }
            seizeWootingUwU = newSeize
            let current = devices
            lock.unlock()

            var changed = false
            for (key, (dev, info)) in current where info.isWootingUwU {
                if newSeize && !info.seized {
                    let rc = IOHIDDeviceOpen(dev, IOOptionBits(kIOHIDOptionsTypeSeizeDevice))
                    if rc == kIOReturnSuccess {
                        lock.lock()
                        devices[key] = (dev, info.withSeized(true))
                        lock.unlock()
                        changed = true
                    }
                } else if !newSeize && info.seized {
                    _ = IOHIDDeviceClose(dev, IOOptionBits(kIOHIDOptionsTypeNone))
                    // Re-open non-seized so the device continues delivering HID events to the manager.
                    _ = IOHIDDeviceOpen(dev, IOOptionBits(kIOHIDOptionsTypeNone))
                    lock.lock()
                    devices[key] = (dev, info.withSeized(false))
                    lock.unlock()
                    changed = true
                }
            }
            if changed {
                onDevicesChanged(snapshotDevices())
            }
        }

        func releaseAllSeized() {
            lock.lock()
            let current = devices
            devices.removeAll()
            lock.unlock()
            for (_, (dev, info)) in current where info.seized {
                _ = IOHIDDeviceClose(dev, IOOptionBits(kIOHIDOptionsTypeNone))
            }
        }

        func handleValue(_ value: IOHIDValue) {
            let element = IOHIDValueGetElement(value)
            let device = IOHIDElementGetDevice(element)
            let key = ObjectIdentifier(device)

            lock.lock()
            let entry = devices[key]
            lock.unlock()
            guard let (_, info) = entry else { return }

            let usagePage = IOHIDElementGetUsagePage(element)
            let usage = IOHIDElementGetUsage(element)
            guard let canonicalKey = KeyCodeMap.canonicalKey(usagePage: usagePage, usage: usage) else {
                return
            }
            let pressed = IOHIDValueGetIntegerValue(value) != 0
            let event = UnifiedInputEvent(
                source: .hidKeypad,
                key: canonicalKey,
                modifiers: [],
                phase: pressed ? .down : .up,
                timestampMs: clock.nowMs(),
                deviceVid: info.vendorId,
                devicePid: info.productId,
                deviceName: info.shortDisplayName
            )
            onEvent(event)
        }
    }

    private let clock: MacroClock
    private let accessStatusChecker: AccessStatusChecker
    private let accessRequester: AccessRequester
    private let lock = NSLock()
    private var seizeWootingUwU: Bool
    private var manager: IOHIDManager?
    private var activeRunLoop: CFRunLoop?
    private var retainedBox: Unmanaged<CallbackBox>?

    public static func defaultInputMonitoringAccessStatus() -> MacroPermissionStatus {
        switch IOHIDCheckAccess(kIOHIDRequestTypeListenEvent) {
        case kIOHIDAccessTypeGranted: return .granted
        case kIOHIDAccessTypeUnknown: return .notDetermined
        default: return .denied
        }
    }

    public init(
        clock: MacroClock = UptimeClock(),
        seizeWootingUwU: Bool = false,
        accessStatusChecker: @escaping AccessStatusChecker = IOHIDManagerKeypadSource.defaultInputMonitoringAccessStatus,
        accessRequester: @escaping AccessRequester = {
            IOHIDRequestAccess(kIOHIDRequestTypeListenEvent)
        }
    ) {
        self.clock = clock
        self.seizeWootingUwU = seizeWootingUwU
        self.accessStatusChecker = accessStatusChecker
        self.accessRequester = accessRequester
    }

    public convenience init(
        clock: MacroClock = UptimeClock(),
        seizeWootingUwU: Bool = false,
        trustChecker: @escaping TrustChecker
    ) {
        self.init(
            clock: clock,
            seizeWootingUwU: seizeWootingUwU,
            accessStatusChecker: { trustChecker() ? .granted : .denied },
            accessRequester: trustChecker
        )
    }

    deinit {
        stop()
    }

    public func isInputMonitoringTrusted() -> Bool {
        accessStatusChecker() == .granted
    }

    public func inputMonitoringAccessStatus() -> MacroPermissionStatus {
        accessStatusChecker()
    }

    public func requestInputMonitoringAccess() -> Bool {
        accessRequester()
    }

    public func connectedDevices() -> [HidDeviceInfo] {
        lock.lock()
        let box = retainedBox?.takeUnretainedValue()
        lock.unlock()
        return box?.snapshotDevices() ?? []
    }

    public func setSeizeWootingUwU(_ seize: Bool) {
        lock.lock()
        seizeWootingUwU = seize
        let box = retainedBox?.takeUnretainedValue()
        lock.unlock()
        box?.updateSeize(seize)
    }

    public func start(
        onEvent: @escaping @Sendable (UnifiedInputEvent) -> Void,
        onDevicesChanged: @escaping @Sendable ([HidDeviceInfo]) -> Void
    ) throws {
        stop()

        // Fail closed before opening the manager when Input Monitoring is not granted.
        // macOS 15 can still report granted while IOHIDManagerOpen returns kIOReturnNotPermitted.
        guard accessStatusChecker() == .granted else {
            throw HidKeypadError.inputMonitoringPermissionDenied
        }

        let mgr = IOHIDManagerCreate(kCFAllocatorDefault, IOOptionBits(kIOHIDOptionsTypeNone))
        let matching: [[String: Any]] = [
            [
                kIOHIDDeviceUsagePageKey as String: kHIDPage_GenericDesktop,
                kIOHIDDeviceUsageKey as String: kHIDUsage_GD_Keyboard,
            ],
            [
                kIOHIDDeviceUsagePageKey as String: kHIDPage_GenericDesktop,
                kIOHIDDeviceUsageKey as String: kHIDUsage_GD_Keypad,
            ],
            [
                kIOHIDDeviceUsagePageKey as String: kHIDPage_Consumer,
                kIOHIDDeviceUsageKey as String: kHIDUsage_Csmr_ConsumerControl,
            ],
        ]
        IOHIDManagerSetDeviceMatchingMultiple(mgr, matching as CFArray)

        lock.lock()
        let initialSeize = seizeWootingUwU
        lock.unlock()

        let box = CallbackBox(
            clock: clock,
            seizeWootingUwU: initialSeize,
            onEvent: onEvent,
            onDevicesChanged: onDevicesChanged
        )
        let retained = Unmanaged.passRetained(box)
        let context = retained.toOpaque()

        IOHIDManagerRegisterDeviceMatchingCallback(mgr, { ctx, _, _, device in
            guard let ctx else { return }
            let box = Unmanaged<CallbackBox>.fromOpaque(ctx).takeUnretainedValue()
            box.attach(device: device)
        }, context)

        IOHIDManagerRegisterDeviceRemovalCallback(mgr, { ctx, _, _, device in
            guard let ctx else { return }
            let box = Unmanaged<CallbackBox>.fromOpaque(ctx).takeUnretainedValue()
            box.detach(device: device)
        }, context)

        IOHIDManagerRegisterInputValueCallback(mgr, { ctx, _, _, value in
            guard let ctx else { return }
            let box = Unmanaged<CallbackBox>.fromOpaque(ctx).takeUnretainedValue()
            box.handleValue(value)
        }, context)

        guard let rl = CFRunLoopGetCurrent() else {
            retained.release()
            throw HidKeypadError.hidManagerOpenFailed(kIOReturnError)
        }

        IOHIDManagerScheduleWithRunLoop(mgr, rl, CFRunLoopMode.commonModes.rawValue)
        let openRc = IOHIDManagerOpen(mgr, IOOptionBits(kIOHIDOptionsTypeNone))
        if openRc != kIOReturnSuccess {
            IOHIDManagerUnscheduleFromRunLoop(mgr, rl, CFRunLoopMode.commonModes.rawValue)
            retained.release()
            if openRc == kIOReturnNotPermitted {
                throw HidKeypadError.inputMonitoringPermissionDenied
            }
            throw HidKeypadError.hidManagerOpenFailed(openRc)
        }

        lock.lock()
        self.manager = mgr
        self.activeRunLoop = rl
        self.retainedBox = retained
        lock.unlock()
    }

    public func stop() {
        lock.lock()
        let mgr = manager
        let rl = activeRunLoop
        let boxRef = retainedBox
        manager = nil
        activeRunLoop = nil
        retainedBox = nil
        lock.unlock()

        if let mgr {
            IOHIDManagerRegisterDeviceMatchingCallback(mgr, nil, nil)
            IOHIDManagerRegisterDeviceRemovalCallback(mgr, nil, nil)
            IOHIDManagerRegisterInputValueCallback(mgr, nil, nil)
            if let rl {
                IOHIDManagerUnscheduleFromRunLoop(mgr, rl, CFRunLoopMode.commonModes.rawValue)
            }
            _ = IOHIDManagerClose(mgr, IOOptionBits(kIOHIDOptionsTypeNone))
        }
        if let boxRef {
            boxRef.takeUnretainedValue().releaseAllSeized()
            boxRef.release()
        }
    }

    /// Extracts metadata for external USB HID keyboards/keypads, skipping built-in Apple internal keyboards.
    private static func extractExternalDeviceInfo(_ device: IOHIDDevice) -> HidDeviceInfo? {
        let vidNum = IOHIDDeviceGetProperty(device, kIOHIDVendorIDKey as CFString) as? NSNumber
        let pidNum = IOHIDDeviceGetProperty(device, kIOHIDProductIDKey as CFString) as? NSNumber
        guard let vidRaw = vidNum?.intValue, let pidRaw = pidNum?.intValue,
            vidRaw > 0, vidRaw <= Int(UInt16.max),
            pidRaw >= 0, pidRaw <= Int(UInt16.max)
        else {
            return nil
        }
        let vid = UInt16(vidRaw)
        let pid = UInt16(pidRaw)

        let transport = (IOHIDDeviceGetProperty(device, kIOHIDTransportKey as CFString) as? String) ?? ""
        let isWooting = HidDeviceInfo.isWootingProduct(vendorId: vid, productId: pid)
        // Skip built-in MacBook SPI/Apple internal keyboards so only external USB HID keypads match.
        if !isWooting {
            if transport.uppercased() == "SPI" {
                return nil
            }
            if vid == 0x05AC && transport.uppercased() != "USB" {
                return nil
            }
        }

        let productName = (IOHIDDeviceGetProperty(device, kIOHIDProductKey as CFString) as? String)
            ?? (isWooting ? "Wooting UwU" : "USB HID Keypad")
        let manufacturer = IOHIDDeviceGetProperty(device, kIOHIDManufacturerKey as CFString) as? String
        let locationId = (IOHIDDeviceGetProperty(device, kIOHIDLocationIDKey as CFString) as? NSNumber)?.uint32Value

        return HidDeviceInfo(
            vendorId: vid,
            productId: pid,
            productName: productName,
            manufacturer: manufacturer,
            locationId: locationId,
            isWootingUwU: isWooting,
            seized: false
        )
    }
}
