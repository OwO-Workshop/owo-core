@preconcurrency import CoreMedia
@preconcurrency import CoreMediaIO
import CoreVideo
import Foundation

private enum CMIOConstants {
    static let providerName = "OwO Speak Camera"
    static let providerManufacturer = "OwO Workshop"
    static let deviceName = "OwO Speak Camera"
    static let deviceModel = "OwO Speak Virtual Camera"
    static let deviceUID = "dev.owo-workshop.owo-speak.camera-device"
    static let deviceUUID = UUID(uuid: (0x9A, 0x1F, 0x3D, 0x20, 0x6B, 0x4E, 0x4C, 0x12, 0x9A, 0x50, 0x0E, 0x05, 0xEA, 0x40, 0x00, 0x01))
    static let sourceStreamUUID = UUID(uuid: (0x9A, 0x1F, 0x3D, 0x20, 0x6B, 0x4E, 0x4C, 0x12, 0x9A, 0x50, 0x0E, 0x05, 0xEA, 0x40, 0x00, 0x02))
    static let sinkStreamUUID = UUID(uuid: (0x9A, 0x1F, 0x3D, 0x20, 0x6B, 0x4E, 0x4C, 0x12, 0x9A, 0x50, 0x0E, 0x05, 0xEA, 0x40, 0x00, 0x03))

    static let width: Int32 = 1280
    static let height: Int32 = 720
    static let frameRate: Int32 = 30
    static let fallbackHoldoffNs: UInt64 = 1_000_000_000
    static let maxOverlayStateBytes = 512

    static let subscriberCountProp = CMIOExtensionProperty(rawValue: "4cc_owoc_glob_0000")
    static let overlayStateProp = CMIOExtensionProperty(rawValue: "4cc_owos_glob_0000")
    static let defaultOverlayStateJSON =
        "{\"biome\":\"minimal\",\"elapsed_sec\":0,\"enabled\":false,\"meeting\":false,\"palette\":\"slate-dark\",\"recording\":false,\"reduce_motion\":false,\"skin\":\"native-minimal\"}"

    static let allowedKeys: Set<String> = ["enabled", "recording", "meeting", "skin", "biome", "palette", "elapsed_sec", "reduce_motion"]
    static let allowedSkins: Set<String> = ["native-minimal", "pixel-biome"]
    // BEGIN GENERATED BIOME CATALOG (scripts/gen_biome_catalog.py)
    static let allowedBiomes: Set<String> = [
        "minimal", "slate-dark", "graphite", "paper-light", "nord-clean", "high-contrast",
        "ancient-temple", "christmas", "cozy-studio", "cyber-arcade", "deep-ocean",
        "enchanted-forest", "fourth-of-july", "halloween", "sakura-shrine", "space",
    ]
    static let allowedPalettes: Set<String> = [
        "minimal", "slate-dark", "graphite", "paper-light", "nord-clean", "high-contrast", "custom",
    ]
    // END GENERATED BIOME CATALOG
}

private enum OverlayStateValidator {
    static func validateJSON(_ raw: String) throws -> String {
        let data = Data(raw.utf8)
        guard !data.isEmpty, data.count <= CMIOConstants.maxOverlayStateBytes else {
            throw err("overlay state JSON must be 1...\(CMIOConstants.maxOverlayStateBytes) UTF-8 bytes")
        }
        guard let parsed = try? JSONSerialization.jsonObject(with: data, options: []),
              let dict = parsed as? [String: Any],
              dict.count == CMIOConstants.allowedKeys.count,
              Set(dict.keys) == CMIOConstants.allowedKeys
        else {
            throw err("overlay state JSON must match exact allowlisted schema")
        }
        for key in ["enabled", "recording", "meeting", "reduce_motion"] where !isBool(dict[key]) {
            throw err("field '\(key)' must be a boolean")
        }
        guard let elapsed = dict["elapsed_sec"] as? NSNumber,
              !isBool(elapsed),
              elapsed.int64Value >= 0,
              elapsed.int64Value <= Int64(UInt32.max),
              elapsed.doubleValue == Double(elapsed.int64Value),
              let skin = dict["skin"] as? String, CMIOConstants.allowedSkins.contains(skin),
              let biome = dict["biome"] as? String, isAllowedBiomeSlug(biome),
              let palette = dict["palette"] as? String, isAllowedPaletteSlug(palette)
        else {
            throw err("unsupported overlay state field value")
        }
        #if NATIVE_MINIMAL_ONLY
        let biomeIsMinimal = CMIOConstants.allowedPalettes.contains(biome) && biome != "custom"
        let paletteIsScheme = CMIOConstants.allowedPalettes.contains(palette) && palette != "minimal"
        if skin != "native-minimal" || !biomeIsMinimal || !paletteIsScheme {
            var clampedDict = dict
            let safePalette = paletteIsScheme ? palette : "slate-dark"
            clampedDict["skin"] = "native-minimal"
            clampedDict["palette"] = safePalette
            if !biomeIsMinimal {
                clampedDict["biome"] = "minimal"
            }
            guard let clampedData = try? JSONSerialization.data(withJSONObject: clampedDict, options: [.sortedKeys]),
                  clampedData.count <= CMIOConstants.maxOverlayStateBytes,
                  let clampedStr = String(data: clampedData, encoding: .utf8)
            else {
                throw err("failed to clamp overlay state JSON")
            }
            return clampedStr
        }
        #endif
        return raw
    }

    private static func isAllowedBiomeSlug(_ slug: String) -> Bool {
        CMIOConstants.allowedBiomes.contains(slug) || isValidCustomPackSlug(slug)
    }

    private static func isAllowedPaletteSlug(_ slug: String) -> Bool {
        CMIOConstants.allowedPalettes.contains(slug) || isValidCustomPackSlug(slug)
    }

    private static func isValidCustomPackSlug(_ raw: String) -> Bool {
        let bytes = Array(raw.utf8)
        guard bytes.count >= 2 && bytes.count <= 32 else { return false }
        let first = bytes[0]
        guard (first >= 97 && first <= 122) || (first >= 48 && first <= 57) else { return false }
        return bytes.allSatisfy {
            ($0 >= 97 && $0 <= 122) || ($0 >= 48 && $0 <= 57) || $0 == 45 || $0 == 95
        }
    }

    private static func isBool(_ value: Any?) -> Bool {
        guard let num = value as? NSNumber else { return false }
        return CFGetTypeID(num) == CFBooleanGetTypeID()
    }

    private static func err(_ message: String) -> NSError {
        NSError(domain: "dev.owo-workshop.owo-speak.camera-extension", code: Int(kCMIOHardwareBadPropertySizeError), userInfo: [NSLocalizedDescriptionKey: message])
    }
}

private func makeVideoFormat() -> CMVideoFormatDescription? {
    var desc: CMVideoFormatDescription?
    let st = CMVideoFormatDescriptionCreate(allocator: kCFAllocatorDefault, codecType: kCVPixelFormatType_32BGRA, width: CMIOConstants.width, height: CMIOConstants.height, extensions: nil, formatDescriptionOut: &desc)
    return st == noErr ? desc : nil
}

private func makeFallbackPool() -> CVPixelBufferPool? {
    let poolAttrs: [CFString: Any] = [kCVPixelBufferPoolMinimumBufferCountKey: 2]
    let pixelAttrs: [CFString: Any] = [
        kCVPixelBufferWidthKey: Int(CMIOConstants.width),
        kCVPixelBufferHeightKey: Int(CMIOConstants.height),
        kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_32BGRA,
        kCVPixelBufferIOSurfacePropertiesKey: [String: Any](),
    ]
    var pool: CVPixelBufferPool?
    let st = CVPixelBufferPoolCreate(kCFAllocatorDefault, poolAttrs as CFDictionary, pixelAttrs as CFDictionary, &pool)
    return st == kCVReturnSuccess ? pool : nil
}

private func makeFallbackSample(pool: CVPixelBufferPool, format: CMVideoFormatDescription) -> (CMSampleBuffer, UInt64)? {
    var pixelBuffer: CVPixelBuffer?
    guard CVPixelBufferPoolCreatePixelBuffer(kCFAllocatorDefault, pool, &pixelBuffer) == kCVReturnSuccess, let pb = pixelBuffer else { return nil }
    CVPixelBufferLockBaseAddress(pb, [])
    if let base = CVPixelBufferGetBaseAddress(pb) {
        // Calm dark slate BGRA pixel (#161A22FF -> bytes 0x22, 0x1A, 0x16, 0xFF).
        var bgra: [UInt8] = [0x22, 0x1A, 0x16, 0xFF]
        memset_pattern4(base, &bgra, CVPixelBufferGetBytesPerRow(pb) * CVPixelBufferGetHeight(pb))
    }
    CVPixelBufferUnlockBaseAddress(pb, [])

    var timing = CMSampleTimingInfo(duration: CMTime(value: 1, timescale: 1), presentationTimeStamp: CMClockGetTime(CMClockGetHostTimeClock()), decodeTimeStamp: .invalid)
    var sb: CMSampleBuffer?
    let st = CMSampleBufferCreateForImageBuffer(allocator: kCFAllocatorDefault, imageBuffer: pb, dataReady: true, makeDataReadyCallback: nil, refcon: nil, formatDescription: format, sampleTiming: &timing, sampleBufferOut: &sb)
    guard st == noErr, let sample = sb else { return nil }
    return (sample, clock_gettime_nsec_np(CLOCK_UPTIME_RAW))
}

private final class SourceStreamSource: NSObject, CMIOExtensionStreamSource, @unchecked Sendable {
    private let queue: DispatchQueue
    private let streamFormat: CMIOExtensionStreamFormat
    private weak var deviceSource: DeviceSource?
    private(set) var stream: CMIOExtensionStream?

    init(format: CMIOExtensionStreamFormat, queue: DispatchQueue, deviceSource: DeviceSource) {
        self.streamFormat = format; self.queue = queue; self.deviceSource = deviceSource
        super.init()
        self.stream = CMIOExtensionStream(localizedName: "OwO Speak Camera Source", streamID: CMIOConstants.sourceStreamUUID, direction: .source, clockType: .hostTime, source: self)
    }

    var formats: [CMIOExtensionStreamFormat] { [streamFormat] }
    var availableProperties: Set<CMIOExtensionProperty> { [.streamActiveFormatIndex, .streamFrameDuration] }

    func streamProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionStreamProperties {
        let props = CMIOExtensionStreamProperties(dictionary: [:])
        if properties.contains(.streamActiveFormatIndex) { props.activeFormatIndex = 0 }
        if properties.contains(.streamFrameDuration) { props.frameDuration = CMTime(value: 1, timescale: CMIOConstants.frameRate) }
        return props
    }

    func setStreamProperties(_ streamProperties: CMIOExtensionStreamProperties) throws { _ = streamProperties }
    func authorizedToStartStream(for client: CMIOExtensionClient) -> Bool { _ = client; return true }

    func startStream() throws {
        queue.async { [weak self] in
            guard let self else { return }
            self.deviceSource?.updateSubscriberCount(max(1, self.stream?.streamingClients.count ?? 1))
        }
    }

    func stopStream() throws {
        queue.async { [weak self] in self?.deviceSource?.updateSubscriberCount(0) }
    }
}

private final class SinkStreamSource: NSObject, CMIOExtensionStreamSource, @unchecked Sendable {
    private let queue: DispatchQueue
    private let streamFormat: CMIOExtensionStreamFormat
    private weak var deviceSource: DeviceSource?
    private(set) var stream: CMIOExtensionStream?
    private var activeClient: CMIOExtensionClient?
    private var consuming = false

    init(format: CMIOExtensionStreamFormat, queue: DispatchQueue, deviceSource: DeviceSource) {
        self.streamFormat = format; self.queue = queue; self.deviceSource = deviceSource
        super.init()
        self.stream = CMIOExtensionStream(localizedName: "OwO Speak Camera Sink", streamID: CMIOConstants.sinkStreamUUID, direction: .sink, clockType: .hostTime, source: self)
    }

    var formats: [CMIOExtensionStreamFormat] { [streamFormat] }
    var availableProperties: Set<CMIOExtensionProperty> {
        [.streamActiveFormatIndex, .streamFrameDuration, .streamSinkBufferQueueSize, .streamSinkBuffersRequiredForStartup]
    }

    func streamProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionStreamProperties {
        let props = CMIOExtensionStreamProperties(dictionary: [:])
        if properties.contains(.streamActiveFormatIndex) { props.activeFormatIndex = 0 }
        if properties.contains(.streamFrameDuration) { props.frameDuration = CMTime(value: 1, timescale: CMIOConstants.frameRate) }
        if properties.contains(.streamSinkBufferQueueSize) { props.sinkBufferQueueSize = 1 }
        if properties.contains(.streamSinkBuffersRequiredForStartup) { props.sinkBuffersRequiredForStartup = 1 }
        return props
    }

    func setStreamProperties(_ streamProperties: CMIOExtensionStreamProperties) throws { _ = streamProperties }
    func authorizedToStartStream(for client: CMIOExtensionClient) -> Bool { queue.sync { activeClient = client }; return true }

    func startStream() throws {
        queue.async { [weak self] in guard let self else { return }; self.consuming = true; self.pullNextSample() }
    }

    func stopStream() throws {
        queue.async { [weak self] in guard let self else { return }; self.consuming = false; self.activeClient = nil }
    }

    private func pullNextSample() {
        guard consuming, let client = activeClient, let sinkStream = stream else { return }
        sinkStream.consumeSampleBuffer(from: client) { [weak self] sampleBuffer, _, discontinuity, _, error in
            guard let self else { return }
            let box = UncheckedSampleBox(sampleBuffer: sampleBuffer)
            self.queue.async {
                guard error == nil, self.consuming else { return }
                if let sample = box.sampleBuffer {
                    self.deviceSource?.forwardSinkSample(sample, discontinuity: discontinuity, hostTimeNs: clock_gettime_nsec_np(CLOCK_UPTIME_RAW))
                }
                self.pullNextSample()
            }
        }
    }
}

private struct UncheckedSampleBox: @unchecked Sendable {
    let sampleBuffer: CMSampleBuffer?
}

private final class DeviceSource: NSObject, CMIOExtensionDeviceSource, @unchecked Sendable {
    private let queue = DispatchQueue(label: "dev.owo-workshop.owo-speak.camera-extension.state")
    private let formatDesc: CMVideoFormatDescription
    private let fallbackPool: CVPixelBufferPool?
    private(set) var device: CMIOExtensionDevice?
    private var sourceStreamSource: SourceStreamSource?
    private var sinkStreamSource: SinkStreamSource?
    private var subscriberCount = 0
    private var overlayStateJSON = CMIOConstants.defaultOverlayStateJSON
    private var lastSinkFrameNs: UInt64 = 0
    private var fallbackTimer: DispatchSourceTimer?

    init?(localizedName: String) {
        guard let formatDesc = makeVideoFormat() else { return nil }
        self.formatDesc = formatDesc
        self.fallbackPool = makeFallbackPool()
        super.init()

        let device = CMIOExtensionDevice(localizedName: localizedName, deviceID: CMIOConstants.deviceUUID, legacyDeviceID: CMIOConstants.deviceUID, source: self)
        self.device = device
        let dur = CMTime(value: 1, timescale: CMIOConstants.frameRate)
        let fmt = CMIOExtensionStreamFormat(formatDescription: formatDesc, maxFrameDuration: dur, minFrameDuration: dur, validFrameDurations: nil)
        let src = SourceStreamSource(format: fmt, queue: queue, deviceSource: self)
        let snk = SinkStreamSource(format: fmt, queue: queue, deviceSource: self)
        self.sourceStreamSource = src
        self.sinkStreamSource = snk
        do {
            if let s = src.stream { try device.addStream(s) }
            if let k = snk.stream { try device.addStream(k) }
        } catch {
            return nil
        }
    }

    var availableProperties: Set<CMIOExtensionProperty> {
        [.deviceTransportType, .deviceModel, CMIOConstants.subscriberCountProp, CMIOConstants.overlayStateProp]
    }

    func deviceProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionDeviceProperties {
        let props = CMIOExtensionDeviceProperties(dictionary: [:])
        if properties.contains(.deviceTransportType) { props.transportType = 0x76697274 } // 'virt'
        if properties.contains(.deviceModel) { props.model = CMIOConstants.deviceModel }
        queue.sync {
            if properties.contains(CMIOConstants.subscriberCountProp) {
                props.setPropertyState(
                    CMIOExtensionPropertyState(value: NSNumber(value: subscriberCount), attributes: CMIOExtensionPropertyAttributes<NSNumber>.readOnlyPropertyAttribute),
                    forProperty: CMIOConstants.subscriberCountProp
                )
            }
            if properties.contains(CMIOConstants.overlayStateProp) {
                props.setPropertyState(CMIOExtensionPropertyState(value: overlayStateJSON as NSString), forProperty: CMIOConstants.overlayStateProp)
            }
        }
        return props
    }

    func setDeviceProperties(_ deviceProperties: CMIOExtensionDeviceProperties) throws {
        guard let prop = deviceProperties.propertiesDictionary[CMIOConstants.overlayStateProp] else { return }
        let raw: String
        if let str = prop.value as? String {
            raw = str
        } else if let data = prop.value as? Data, let str = String(data: data, encoding: .utf8) {
            raw = str
        } else {
            throw NSError(domain: "dev.owo-workshop.owo-speak.camera-extension", code: Int(kCMIOHardwareBadPropertySizeError), userInfo: [NSLocalizedDescriptionKey: "overlay state requires UTF-8 string or data"])
        }
        let validated = try OverlayStateValidator.validateJSON(raw)
        queue.sync { overlayStateJSON = validated }
        device?.notifyPropertiesChanged([CMIOConstants.overlayStateProp: CMIOExtensionPropertyState(value: validated as NSString)])
    }

    func updateSubscriberCount(_ count: Int) {
        let clamped = max(0, count)
        guard clamped != subscriberCount else { return }
        subscriberCount = clamped
        if clamped > 0 {
            if fallbackTimer == nil {
                // 1 fps standby fallback ONLY while subscribed; zero timer spin when 'owoc' == 0.
                let timer = DispatchSource.makeTimerSource(queue: queue)
                timer.schedule(deadline: .now(), repeating: .seconds(1), leeway: .milliseconds(50))
                timer.setEventHandler { [weak self] in self?.emitFallbackIfHostIdle() }
                timer.resume()
                fallbackTimer = timer
            }
        } else {
            fallbackTimer?.cancel()
            fallbackTimer = nil
        }
        device?.notifyPropertiesChanged([
            CMIOConstants.subscriberCountProp: CMIOExtensionPropertyState(value: NSNumber(value: clamped), attributes: CMIOExtensionPropertyAttributes<NSNumber>.readOnlyPropertyAttribute),
        ])
    }

    func forwardSinkSample(_ sample: CMSampleBuffer, discontinuity: CMIOExtensionStream.DiscontinuityFlags, hostTimeNs: UInt64) {
        lastSinkFrameNs = hostTimeNs
        guard subscriberCount > 0, let sourceStream = sourceStreamSource?.stream else { return }
        sourceStream.send(sample, discontinuity: discontinuity, hostTimeInNanoseconds: hostTimeNs)
    }

    private func emitFallbackIfHostIdle() {
        guard subscriberCount > 0, let sourceStream = sourceStreamSource?.stream, let pool = fallbackPool else { return }
        let nowNs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
        if lastSinkFrameNs > 0, nowNs >= lastSinkFrameNs, (nowNs - lastSinkFrameNs) < CMIOConstants.fallbackHoldoffNs { return }
        if let (sample, hostNs) = makeFallbackSample(pool: pool, format: formatDesc) {
            sourceStream.send(sample, discontinuity: [], hostTimeInNanoseconds: hostNs)
        }
    }
}

private final class ProviderSource: NSObject, CMIOExtensionProviderSource, @unchecked Sendable {
    private(set) var provider: CMIOExtensionProvider?
    private let deviceSource: DeviceSource?

    init(clientQueue: DispatchQueue?) {
        self.deviceSource = DeviceSource(localizedName: CMIOConstants.deviceName)
        super.init()
        let provider = CMIOExtensionProvider(source: self, clientQueue: clientQueue)
        self.provider = provider
        if let device = deviceSource?.device {
            do {
                try provider.addDevice(device)
            } catch {
                FileHandle.standardError.write(Data("OwOSpeakCameraExtension addDevice failed: \(error)\n".utf8))
            }
        }
    }

    func connect(to client: CMIOExtensionClient) throws { _ = client }
    func disconnect(from client: CMIOExtensionClient) { _ = client }
    var availableProperties: Set<CMIOExtensionProperty> { [.providerName, .providerManufacturer] }

    func providerProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionProviderProperties {
        let props = CMIOExtensionProviderProperties(dictionary: [:])
        if properties.contains(.providerName) { props.name = CMIOConstants.providerName }
        if properties.contains(.providerManufacturer) { props.manufacturer = CMIOConstants.providerManufacturer }
        return props
    }

    func setProviderProperties(_ providerProperties: CMIOExtensionProviderProperties) throws { _ = providerProperties }
}

private let providerSource = ProviderSource(clientQueue: nil)
if let provider = providerSource.provider {
    CMIOExtensionProvider.startService(provider: provider)
    CFRunLoopRun()
}
