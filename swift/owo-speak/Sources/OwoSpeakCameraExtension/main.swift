@preconcurrency import CoreMedia
@preconcurrency import CoreMediaIO
import CoreVideo
import Foundation
import SpeakCameraContract

private enum CMIOProperties {
    static let subscriberCount = CMIOExtensionProperty(rawValue: CameraBridgeConstants.subscriberCountPropertyRawValue)
    static let overlayState = CMIOExtensionProperty(rawValue: CameraBridgeConstants.overlayStatePropertyRawValue)
}

private func makeVideoFormat() -> CMVideoFormatDescription? {
    var desc: CMVideoFormatDescription?
    let st = CMVideoFormatDescriptionCreate(
        allocator: kCFAllocatorDefault,
        codecType: kCVPixelFormatType_32BGRA,
        width: CameraBridgeConstants.width,
        height: CameraBridgeConstants.height,
        extensions: nil,
        formatDescriptionOut: &desc
    )
    return st == noErr ? desc : nil
}

private func makeFallbackPool() -> CVPixelBufferPool? {
    let poolAttrs: [CFString: Any] = [kCVPixelBufferPoolMinimumBufferCountKey: 2]
    let pixelAttrs: [CFString: Any] = [
        kCVPixelBufferWidthKey: Int(CameraBridgeConstants.width),
        kCVPixelBufferHeightKey: Int(CameraBridgeConstants.height),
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
        self.stream = CMIOExtensionStream(localizedName: "OwO Speak Camera Source", streamID: CameraBridgeConstants.sourceStreamUUID, direction: .source, clockType: .hostTime, source: self)
    }

    var formats: [CMIOExtensionStreamFormat] { [streamFormat] }
    var availableProperties: Set<CMIOExtensionProperty> { [.streamActiveFormatIndex, .streamFrameDuration] }

    func streamProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionStreamProperties {
        let props = CMIOExtensionStreamProperties(dictionary: [:])
        if properties.contains(.streamActiveFormatIndex) { props.activeFormatIndex = 0 }
        if properties.contains(.streamFrameDuration) { props.frameDuration = CMTime(value: 1, timescale: CameraBridgeConstants.frameRate) }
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
        self.stream = CMIOExtensionStream(localizedName: "OwO Speak Camera Sink", streamID: CameraBridgeConstants.sinkStreamUUID, direction: .sink, clockType: .hostTime, source: self)
    }

    var formats: [CMIOExtensionStreamFormat] { [streamFormat] }
    var availableProperties: Set<CMIOExtensionProperty> {
        [.streamActiveFormatIndex, .streamFrameDuration, .streamSinkBufferQueueSize, .streamSinkBuffersRequiredForStartup]
    }

    func streamProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionStreamProperties {
        let props = CMIOExtensionStreamProperties(dictionary: [:])
        if properties.contains(.streamActiveFormatIndex) { props.activeFormatIndex = 0 }
        if properties.contains(.streamFrameDuration) { props.frameDuration = CMTime(value: 1, timescale: CameraBridgeConstants.frameRate) }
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
    private var overlayStateJSON = CameraBridgeConstants.defaultOverlayStateJSON
    private var lastSinkFrameNs: UInt64 = 0
    private var fallbackTimer: DispatchSourceTimer?

    init?(localizedName: String) {
        guard let formatDesc = makeVideoFormat() else { return nil }
        self.formatDesc = formatDesc
        self.fallbackPool = makeFallbackPool()
        super.init()

        let device = CMIOExtensionDevice(localizedName: localizedName, deviceID: CameraBridgeConstants.deviceUUID, legacyDeviceID: CameraBridgeConstants.virtualDeviceUID, source: self)
        self.device = device
        let dur = CMTime(value: 1, timescale: CameraBridgeConstants.frameRate)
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
        [.deviceTransportType, .deviceModel, CMIOProperties.subscriberCount, CMIOProperties.overlayState]
    }

    func deviceProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionDeviceProperties {
        let props = CMIOExtensionDeviceProperties(dictionary: [:])
        if properties.contains(.deviceTransportType) { props.transportType = 0x76697274 } // 'virt'
        if properties.contains(.deviceModel) { props.model = CameraBridgeConstants.deviceModel }
        queue.sync {
            if properties.contains(CMIOProperties.subscriberCount) {
                props.setPropertyState(
                    CMIOExtensionPropertyState(value: NSNumber(value: subscriberCount), attributes: CMIOExtensionPropertyAttributes<NSNumber>.readOnlyPropertyAttribute),
                    forProperty: CMIOProperties.subscriberCount
                )
            }
            if properties.contains(CMIOProperties.overlayState) {
                props.setPropertyState(CMIOExtensionPropertyState(value: overlayStateJSON as NSString), forProperty: CMIOProperties.overlayState)
            }
        }
        return props
    }

    func setDeviceProperties(_ deviceProperties: CMIOExtensionDeviceProperties) throws {
        guard let prop = deviceProperties.propertiesDictionary[CMIOProperties.overlayState] else { return }
        let raw: String
        if let str = prop.value as? String {
            raw = str
        } else if let data = prop.value as? Data, let str = String(data: data, encoding: .utf8) {
            raw = str
        } else {
            throw NSError(domain: CameraBridgeConstants.extensionBundleIdentifier, code: Int(kCMIOHardwareBadPropertySizeError), userInfo: [NSLocalizedDescriptionKey: "overlay state requires UTF-8 string or data"])
        }
        let validated: String
        do {
            // Sandboxed system extension cannot scan $OWO_HOME/packs/biomes/; custom pack slugs pass
            // syntax validation outside NATIVE_MINIMAL_ONLY and fail-closed clamp to canonical schemes under -DNATIVE_MINIMAL_ONLY.
            validated = try CameraOverlayValidator.validateJSON(raw, catalog: .shared, allowUnregisteredSlugs: true)
        } catch {
            throw NSError(
                domain: CameraBridgeConstants.extensionBundleIdentifier,
                code: Int(kCMIOHardwareBadPropertySizeError),
                userInfo: [NSLocalizedDescriptionKey: "\(error)"]
            )
        }
        queue.sync { overlayStateJSON = validated }
        device?.notifyPropertiesChanged([CMIOProperties.overlayState: CMIOExtensionPropertyState(value: validated as NSString)])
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
            CMIOProperties.subscriberCount: CMIOExtensionPropertyState(value: NSNumber(value: clamped), attributes: CMIOExtensionPropertyAttributes<NSNumber>.readOnlyPropertyAttribute),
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
        if lastSinkFrameNs > 0, nowNs >= lastSinkFrameNs, (nowNs - lastSinkFrameNs) < CameraBridgeConstants.fallbackHoldoffNs { return }
        if let (sample, hostNs) = makeFallbackSample(pool: pool, format: formatDesc) {
            sourceStream.send(sample, discontinuity: [], hostTimeInNanoseconds: hostNs)
        }
    }
}

private final class ProviderSource: NSObject, CMIOExtensionProviderSource, @unchecked Sendable {
    private(set) var provider: CMIOExtensionProvider?
    private let deviceSource: DeviceSource?

    init(clientQueue: DispatchQueue?) {
        self.deviceSource = DeviceSource(localizedName: CameraBridgeConstants.virtualDeviceName)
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
        if properties.contains(.providerName) { props.name = CameraBridgeConstants.providerName }
        if properties.contains(.providerManufacturer) { props.manufacturer = CameraBridgeConstants.providerManufacturer }
        return props
    }

    func setProviderProperties(_ providerProperties: CMIOExtensionProviderProperties) throws { _ = providerProperties }
}

private let providerSource = ProviderSource(clientQueue: nil)
if let provider = providerSource.provider {
    CMIOExtensionProvider.startService(provider: provider)
    CFRunLoopRun()
}
