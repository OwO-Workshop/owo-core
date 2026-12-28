import AppKit
import ApplicationServices
import CoreGraphics
@preconcurrency import AVFoundation
@preconcurrency import CoreMedia
@preconcurrency import CoreMediaIO
import CoreVideo
import Foundation
import OwoSpeakCore
import SpeakSkin
@preconcurrency import SystemExtensions
@preconcurrency import Speech

// MARK: - Live Physical Camera Capture Backend (AVCaptureSession)

private final class LiveAVCaptureBackend: NSObject, CameraCaptureBackend, AVCaptureVideoDataOutputSampleBufferDelegate, @unchecked Sendable {
    private let sessionQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.camera-capture")
    private var session: AVCaptureSession?
    private var onFrame: (@Sendable (CVPixelBuffer, UInt64) -> Void)?

    func startCapture(
        excludingDeviceUID: String,
        onFrame: @escaping @Sendable (CVPixelBuffer, UInt64) -> Void
    ) throws {
        guard AVCaptureDevice.authorizationStatus(for: .video) == .authorized else {
            throw CameraBridgeError.cameraPermissionDenied
        }

        try sessionQueue.sync {
            if session?.isRunning == true {
                self.onFrame = onFrame
                return
            }

            let discovery = AVCaptureDevice.DiscoverySession(
                deviceTypes: [.builtInWideAngleCamera, .external, .continuityCamera],
                mediaType: .video,
                position: .unspecified
            )
            let descriptors = discovery.devices.map {
                CameraCaptureDeviceDescriptor(uniqueID: $0.uniqueID, localizedName: $0.localizedName)
            }
            guard let chosen = CameraBridgeController.selectPhysicalCaptureDevice(
                from: descriptors,
                excludingDeviceUID: excludingDeviceUID
            ),
                  let device = discovery.devices.first(where: { $0.uniqueID == chosen.uniqueID })
            else {
                throw CameraBridgeError.noPhysicalCameraAvailable
            }

            let captureSession = AVCaptureSession()
            captureSession.beginConfiguration()
            if captureSession.canSetSessionPreset(.hd1280x720) {
                captureSession.sessionPreset = .hd1280x720
            }

            let input: AVCaptureDeviceInput
            do {
                input = try AVCaptureDeviceInput(device: device)
            } catch {
                captureSession.commitConfiguration()
                throw CameraBridgeError.captureSetupFailed("device input failed: \(error)")
            }
            guard captureSession.canAddInput(input) else {
                captureSession.commitConfiguration()
                throw CameraBridgeError.captureSetupFailed("unable to add physical camera input")
            }
            captureSession.addInput(input)

            let output = AVCaptureVideoDataOutput()
            output.alwaysDiscardsLateVideoFrames = true
            output.videoSettings = [
                kCVPixelBufferPixelFormatTypeKey as String: Int(kCVPixelFormatType_32BGRA),
            ]
            output.setSampleBufferDelegate(self, queue: sessionQueue)
            guard captureSession.canAddOutput(output) else {
                captureSession.commitConfiguration()
                throw CameraBridgeError.captureSetupFailed("unable to add video data output")
            }
            captureSession.addOutput(output)
            captureSession.commitConfiguration()

            self.onFrame = onFrame
            self.session = captureSession
            captureSession.startRunning()
            guard captureSession.isRunning else {
                throw CameraBridgeError.captureSetupFailed("camera session did not start")
            }
        }
    }

    func stopCapture() {
        sessionQueue.sync {
            onFrame = nil
            if let existing = session {
                if existing.isRunning {
                    existing.stopRunning()
                }
                session = nil
            }
        }
    }

    func captureOutput(
        _ output: AVCaptureOutput,
        didOutput sampleBuffer: CMSampleBuffer,
        from connection: AVCaptureConnection
    ) {
        _ = (output, connection)
        guard let handler = onFrame,
              let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer)
        else {
            return
        }
        let pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer)
        let ptsNs: UInt64
        if pts.isValid, pts.seconds.isFinite, pts.seconds >= 0 {
            ptsNs = UInt64(pts.seconds * 1_000_000_000.0)
        } else {
            ptsNs = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
        }
        handler(pixelBuffer, ptsNs)
    }
}

// MARK: - Live CoreMediaIO HAL Sink & Property Backend

private func cmioSinkQueueAlteredNoOp(_ streamID: CMIOStreamID, _ token: UnsafeMutableRawPointer?, _ refCon: UnsafeMutableRawPointer?) {
    _ = (streamID, token, refCon)
}

private final class LiveCMIOSinkBackend: CameraCMIOSinkBackend, @unchecked Sendable {
    private let queue = DispatchQueue(label: "dev.owo-workshop.owo-speak.cmio-sink")
    private let onSubscriberCountChanged: @Sendable (Int) -> Void
    private let onDevicePresenceChanged: @Sendable (Bool) -> Void

    private var deviceID: CMIOObjectID = CMIOObjectID(kCMIOObjectUnknown)
    private var sinkStreamID: CMIOStreamID = CMIOStreamID(kCMIOObjectUnknown)
    private var sinkQueue: CMSimpleQueue?
    private var sinkRunning = false
    private var deviceListenerBlock: CMIOObjectPropertyListenerBlock?
    private var subscriberListenerBlock: CMIOObjectPropertyListenerBlock?

    init(
        onSubscriberCountChanged: @escaping @Sendable (Int) -> Void,
        onDevicePresenceChanged: @escaping @Sendable (Bool) -> Void
    ) {
        self.onSubscriberCountChanged = onSubscriberCountChanged
        self.onDevicePresenceChanged = onDevicePresenceChanged
    }

    func startObserving() {
        queue.async { [weak self] in
            self?.installSystemDeviceListener()
            self?.refreshVirtualDeviceLocked()
        }
    }

    func stopObserving() {
        queue.sync {
            stopSinkLocked()
            removeSubscriberListenerLocked()
            if let block = deviceListenerBlock {
                var addr = CMIOObjectPropertyAddress(
                    mSelector: CMIOObjectPropertySelector(kCMIOHardwarePropertyDevices),
                    mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
                    mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
                )
                CMIOObjectRemovePropertyListenerBlock(CMIOObjectID(kCMIOObjectSystemObject), &addr, queue, block)
                deviceListenerBlock = nil
            }
            deviceID = CMIOObjectID(kCMIOObjectUnknown)
        }
    }

    var isVirtualDevicePresent: Bool {
        queue.sync { deviceID != CMIOObjectID(kCMIOObjectUnknown) }
    }

    func startSinkStream() throws {
        try queue.sync {
            if deviceID == CMIOObjectID(kCMIOObjectUnknown) {
                refreshVirtualDeviceLocked()
            }
            guard deviceID != CMIOObjectID(kCMIOObjectUnknown) else {
                throw CameraBridgeError.virtualDeviceUnavailable
            }
            guard !sinkRunning else { return }

            guard let streamID = findSinkStreamID(for: deviceID) else {
                throw CameraBridgeError.virtualDeviceUnavailable
            }
            var bufferQueue: Unmanaged<CMSimpleQueue>?
            let qStatus = CMIOStreamCopyBufferQueue(streamID, cmioSinkQueueAlteredNoOp, nil, &bufferQueue)
            guard qStatus == noErr, let unwrappedQueue = bufferQueue?.takeRetainedValue() else {
                throw CameraBridgeError.cmioOperationFailed("CMIOStreamCopyBufferQueue", qStatus)
            }
            let startStatus = CMIODeviceStartStream(deviceID, streamID)
            guard startStatus == noErr else {
                throw CameraBridgeError.cmioOperationFailed("CMIODeviceStartStream", startStatus)
            }
            sinkStreamID = streamID
            sinkQueue = unwrappedQueue
            sinkRunning = true
        }
    }

    func stopSinkStream() {
        queue.sync {
            stopSinkLocked()
        }
    }

    func enqueue(pixelBuffer: CVPixelBuffer, presentationTimeNs: UInt64) throws {
        try queue.sync {
            guard sinkRunning, let q = sinkQueue else { return }
            let cap = CMSimpleQueueGetCapacity(q)
            guard cap > 0, CMSimpleQueueGetCount(q) < cap else { return }

            var formatDesc: CMVideoFormatDescription?
            let fmtStatus = CMVideoFormatDescriptionCreateForImageBuffer(
                allocator: kCFAllocatorDefault,
                imageBuffer: pixelBuffer,
                formatDescriptionOut: &formatDesc
            )
            guard fmtStatus == noErr, let format = formatDesc else {
                throw CameraBridgeError.cmioOperationFailed("CMVideoFormatDescriptionCreateForImageBuffer", fmtStatus)
            }

            let clampedPts = CMTimeValue(min(presentationTimeNs, UInt64(Int64.max)))
            var timing = CMSampleTimingInfo(
                duration: CMTime(value: 1, timescale: 30),
                presentationTimeStamp: CMTime(value: clampedPts, timescale: 1_000_000_000),
                decodeTimeStamp: .invalid
            )
            var sampleBuffer: CMSampleBuffer?
            let sbStatus = CMSampleBufferCreateForImageBuffer(
                allocator: kCFAllocatorDefault,
                imageBuffer: pixelBuffer,
                dataReady: true,
                makeDataReadyCallback: nil,
                refcon: nil,
                formatDescription: format,
                sampleTiming: &timing,
                sampleBufferOut: &sampleBuffer
            )
            guard sbStatus == noErr, let sb = sampleBuffer else {
                throw CameraBridgeError.cmioOperationFailed("CMSampleBufferCreateForImageBuffer", sbStatus)
            }

            let retained = Unmanaged.passRetained(sb)
            let enqStatus = CMSimpleQueueEnqueue(q, element: retained.toOpaque())
            if enqStatus != noErr {
                retained.release()
                if enqStatus != kCMSimpleQueueError_QueueIsFull {
                    throw CameraBridgeError.cmioOperationFailed("CMSimpleQueueEnqueue", enqStatus)
                }
            }
        }
    }

    func pushOverlayStateJSON(_ json: String) throws {
        try queue.sync {
            guard deviceID != CMIOObjectID(kCMIOObjectUnknown) else { return }
            var addr = CMIOObjectPropertyAddress(
                mSelector: CameraBridgeConstants.overlayStateFourCC,
                mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
                mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
            )
            guard CMIOObjectHasProperty(deviceID, &addr) else { return }
            var cfString: CFString = json as CFString
            let status = withUnsafePointer(to: &cfString) { ptr in
                CMIOObjectSetPropertyData(
                    deviceID,
                    &addr,
                    0,
                    nil,
                    UInt32(MemoryLayout<CFString>.size),
                    ptr
                )
            }
            if status != noErr {
                throw CameraBridgeError.cmioOperationFailed("CMIOObjectSetPropertyData('owos')", status)
            }
        }
    }

    // MARK: - Private CMIO HAL Helpers

    private func stopSinkLocked() {
        if sinkRunning,
           deviceID != CMIOObjectID(kCMIOObjectUnknown),
           sinkStreamID != CMIOStreamID(kCMIOObjectUnknown) {
            CMIODeviceStopStream(deviceID, sinkStreamID)
            var ignoredQueue: Unmanaged<CMSimpleQueue>?
            CMIOStreamCopyBufferQueue(sinkStreamID, nil, nil, &ignoredQueue)
        }
        sinkRunning = false
        sinkStreamID = CMIOStreamID(kCMIOObjectUnknown)
        sinkQueue = nil
    }

    private func installSystemDeviceListener() {
        guard deviceListenerBlock == nil else { return }
        var addr = CMIOObjectPropertyAddress(
            mSelector: CMIOObjectPropertySelector(kCMIOHardwarePropertyDevices),
            mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
            mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
        )
        let block: CMIOObjectPropertyListenerBlock = { [weak self] _, _ in
            self?.refreshVirtualDeviceLocked()
        }
        if CMIOObjectAddPropertyListenerBlock(CMIOObjectID(kCMIOObjectSystemObject), &addr, queue, block) == noErr {
            deviceListenerBlock = block
        }
    }

    private func refreshVirtualDeviceLocked() {
        let found = locateVirtualDeviceID()
        if found == deviceID {
            if found != CMIOObjectID(kCMIOObjectUnknown) {
                onSubscriberCountChanged(readSubscriberCountLocked(deviceID: found))
            }
            return
        }

        stopSinkLocked()
        removeSubscriberListenerLocked()
        deviceID = found
        let isPresent = (found != CMIOObjectID(kCMIOObjectUnknown))
        onDevicePresenceChanged(isPresent)

        if isPresent {
            installSubscriberListenerLocked(deviceID: found)
            onSubscriberCountChanged(readSubscriberCountLocked(deviceID: found))
        } else {
            onSubscriberCountChanged(0)
        }
    }

    private func installSubscriberListenerLocked(deviceID target: CMIOObjectID) {
        var addr = CMIOObjectPropertyAddress(
            mSelector: CameraBridgeConstants.subscriberCountFourCC,
            mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
            mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
        )
        guard CMIOObjectHasProperty(target, &addr) else { return }
        let block: CMIOObjectPropertyListenerBlock = { [weak self] _, _ in
            guard let self, self.deviceID == target else { return }
            self.onSubscriberCountChanged(self.readSubscriberCountLocked(deviceID: target))
        }
        if CMIOObjectAddPropertyListenerBlock(target, &addr, queue, block) == noErr {
            subscriberListenerBlock = block
        }
    }

    private func removeSubscriberListenerLocked() {
        guard let block = subscriberListenerBlock, deviceID != CMIOObjectID(kCMIOObjectUnknown) else {
            subscriberListenerBlock = nil
            return
        }
        var addr = CMIOObjectPropertyAddress(
            mSelector: CameraBridgeConstants.subscriberCountFourCC,
            mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
            mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
        )
        CMIOObjectRemovePropertyListenerBlock(deviceID, &addr, queue, block)
        subscriberListenerBlock = nil
    }

    private func readSubscriberCountLocked(deviceID target: CMIOObjectID) -> Int {
        var addr = CMIOObjectPropertyAddress(
            mSelector: CameraBridgeConstants.subscriberCountFourCC,
            mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
            mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
        )
        guard CMIOObjectHasProperty(target, &addr) else { return 0 }
        var dataSize: UInt32 = 0
        guard CMIOObjectGetPropertyDataSize(target, &addr, 0, nil, &dataSize) == noErr else { return 0 }
        if dataSize == UInt32(MemoryLayout<UInt32>.size) {
            var count: UInt32 = 0
            var usedSize: UInt32 = 0
            let status = CMIOObjectGetPropertyData(target, &addr, 0, nil, dataSize, &usedSize, &count)
            return status == noErr ? Int(count) : 0
        }
        guard dataSize == UInt32(MemoryLayout<Unmanaged<CFTypeRef>?>.size) else { return 0 }
        var rawValue: Unmanaged<CFTypeRef>?
        var usedSize: UInt32 = 0
        let status = withUnsafeMutablePointer(to: &rawValue) { ptr in
            CMIOObjectGetPropertyData(target, &addr, 0, nil, dataSize, &usedSize, ptr)
        }
        guard status == noErr, let cfValue = rawValue?.takeRetainedValue() else { return 0 }
        if let num = cfValue as? NSNumber {
            return max(0, num.intValue)
        }
        if let str = cfValue as? String, let parsed = Int(str.trimmingCharacters(in: .whitespacesAndNewlines)) {
            return max(0, parsed)
        }
        return 0
    }

    private func locateVirtualDeviceID() -> CMIOObjectID {
        var addr = CMIOObjectPropertyAddress(
            mSelector: CMIOObjectPropertySelector(kCMIOHardwarePropertyDevices),
            mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
            mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
        )
        var dataSize: UInt32 = 0
        guard CMIOObjectGetPropertyDataSize(CMIOObjectID(kCMIOObjectSystemObject), &addr, 0, nil, &dataSize) == noErr,
              dataSize > 0
        else {
            return CMIOObjectID(kCMIOObjectUnknown)
        }
        let count = Int(dataSize) / MemoryLayout<CMIOObjectID>.size
        var devices = [CMIOObjectID](repeating: CMIOObjectID(kCMIOObjectUnknown), count: count)
        var used: UInt32 = 0
        let status = devices.withUnsafeMutableBytes { rawBuf -> OSStatus in
            guard let base = rawBuf.baseAddress else { return OSStatus(kCMIOHardwareBadPropertySizeError) }
            return CMIOObjectGetPropertyData(CMIOObjectID(kCMIOObjectSystemObject), &addr, 0, nil, dataSize, &used, base)
        }
        guard status == noErr else { return CMIOObjectID(kCMIOObjectUnknown) }

        for dev in devices where dev != CMIOObjectID(kCMIOObjectUnknown) {
            if readDeviceUID(dev) == CameraBridgeConstants.virtualDeviceUID {
                return dev
            }
        }
        return CMIOObjectID(kCMIOObjectUnknown)
    }

    private func readDeviceUID(_ dev: CMIOObjectID) -> String? {
        var addr = CMIOObjectPropertyAddress(
            mSelector: CMIOObjectPropertySelector(kCMIODevicePropertyDeviceUID),
            mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
            mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
        )
        var rawUID: Unmanaged<CFString>?
        var used: UInt32 = 0
        let size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        let status = withUnsafeMutablePointer(to: &rawUID) { ptr in
            CMIOObjectGetPropertyData(dev, &addr, 0, nil, size, &used, ptr)
        }
        guard status == noErr, let cfStr = rawUID?.takeRetainedValue() else { return nil }
        return cfStr as String
    }

    private func findSinkStreamID(for dev: CMIOObjectID) -> CMIOStreamID? {
        var addr = CMIOObjectPropertyAddress(
            mSelector: CMIOObjectPropertySelector(kCMIODevicePropertyStreams),
            mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
            mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
        )
        var dataSize: UInt32 = 0
        guard CMIOObjectGetPropertyDataSize(dev, &addr, 0, nil, &dataSize) == noErr, dataSize > 0 else { return nil }
        let count = Int(dataSize) / MemoryLayout<CMIOStreamID>.size
        var streams = [CMIOStreamID](repeating: CMIOStreamID(kCMIOObjectUnknown), count: count)
        var used: UInt32 = 0
        let status = streams.withUnsafeMutableBytes { rawBuf -> OSStatus in
            guard let base = rawBuf.baseAddress else { return OSStatus(kCMIOHardwareBadPropertySizeError) }
            return CMIOObjectGetPropertyData(dev, &addr, 0, nil, dataSize, &used, base)
        }
        guard status == noErr else { return nil }

        for stream in streams {
            var dirAddr = CMIOObjectPropertyAddress(
                mSelector: CMIOObjectPropertySelector(kCMIOStreamPropertyDirection),
                mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
                mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain)
            )
            var direction: UInt32 = 1 // 1 = input/source, 0 = output/sink in CMIO HAL
            var dirUsed: UInt32 = 0
            let dirStatus = CMIOObjectGetPropertyData(stream, &dirAddr, 0, nil, UInt32(MemoryLayout<UInt32>.size), &dirUsed, &direction)
            if dirStatus == noErr && direction == 0 {
                return stream
            }
        }
        return nil
    }
}

// MARK: - Host Camera Bridge & OSSystemExtensionManager Coordinator

final class HostCameraBridge: NSObject, OSSystemExtensionRequestDelegate, @unchecked Sendable {
    private let stateLock = NSLock()
    private let extensionQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.sysx-manager")
    private let activationGuard: CameraExtensionActivationGuard
    private let captureBackend: LiveAVCaptureBackend
    private var sinkBackend: LiveCMIOSinkBackend?
    private var bridgeController: CameraBridgeController?
    private let onWarning: (@Sendable (String) -> Void)?

    private var activation: CameraExtensionStatus = .notInstalled
    private var stopped = false
    private var _onStatusChanged: (@MainActor @Sendable () -> Void)?
    private var _onCameraPermissionNeeded: (@MainActor @Sendable () -> Void)?
    private var pendingExtensionCompletion: (@Sendable () -> Void)?
    private var activeExtensionRequest: OSSystemExtensionRequest?

    init(
        skinGuard: SpeakSkinGuard,
        activationGuard: CameraExtensionActivationGuard = CameraExtensionActivationGuard(),
        onWarning: (@Sendable (String) -> Void)? = nil
    ) {
        self.activationGuard = activationGuard
        self.captureBackend = LiveAVCaptureBackend()
        self.onWarning = onWarning
        super.init()

        let compositor = CameraOverlayCompositor(skinGuard: skinGuard)
        let sink = LiveCMIOSinkBackend(
            // CMIO delivers these on the sink's serial queue. Both handlers call
            // back into that queue synchronously, so deliver in order on main.
            onSubscriberCountChanged: { [weak self] count in
                DispatchQueue.main.async {
                    guard let self, !self.stopped else { return }
                    self.bridgeController?.updateSubscriberCount(count)
                    if count > 0,
                       self.bridgeController?.currentOverlayState.enabled == true,
                       AVCaptureDevice.authorizationStatus(for: .video) != .authorized {
                        let callback = self.stateLock.withLock { self._onCameraPermissionNeeded }
                        MainActor.assumeIsolated {
                            callback?()
                        }
                    }
                }
            },
            onDevicePresenceChanged: { [weak self] present in
                DispatchQueue.main.async {
                    guard let self, !self.stopped else { return }
                    self.setActivation(present ? .active : .notInstalled)
                    if present { self.bridgeController?.republishOverlayState() }
                }
            }
        )
        self.sinkBackend = sink
        self.bridgeController = CameraBridgeController(
            captureBackend: captureBackend,
            sinkBackend: sink,
            compositor: compositor,
            onWarning: onWarning
        )
    }

    func startObserving() {
        sinkBackend?.startObserving()
    }

    var onStatusChanged: (@MainActor @Sendable () -> Void)? {
        get { stateLock.withLock { _onStatusChanged } }
        set { stateLock.withLock { _onStatusChanged = newValue } }
    }

    var onCameraPermissionNeeded: (@MainActor @Sendable () -> Void)? {
        get { stateLock.withLock { _onCameraPermissionNeeded } }
        set { stateLock.withLock { _onCameraPermissionNeeded = newValue } }
    }

    func setupStatus() -> SpeakSetupStatus {
        let present = sinkBackend?.isVirtualDevicePresent ?? false
        let eligible = activationGuard.evaluate(bundleURL: Bundle.main.bundleURL, isExtensionActive: present)
        let state = stateLock.withLock { activation }
        let status = eligible == .notInstalled && state != .active ? state : eligible
        return SpeakSetupStatus(permissions: .current(), extensionStatus: status, devicePresent: present,
                                capturing: bridgeController?.isCapturing ?? false,
                                subscribers: bridgeController?.subscriberCount ?? 0)
    }

    func updateOverlayState(_ state: CameraOverlayState) {
        bridgeController?.updateOverlayState(state)
    }

    func performSetup(
        _ target: SpeakSetupTarget,
        mode: SpeakPermissionMode = .auto,
        completion: @escaping @Sendable () -> Void
    ) {
        DispatchQueue.main.async { [weak self] in
            guard let self, !self.stopped else { completion(); return }
            let finish: @Sendable () -> Void = { [weak self] in
                completion()
                DispatchQueue.main.async {
                    guard let self, !self.stopped else { return }
                    self.recheckCameraAccess()
                    self.onStatusChanged?()
                }
            }
            if mode == .recheck {
                finish()
                return
            }
            let state = self.setupStatus()
            if mode == .openSettings {
                self.openSettings(urlString: target.settingsURL)
                finish()
                return
            }
            switch target {
            case .camera, .microphone:
                let camera = target == .camera
                let permission = camera ? state.permissions.camera : state.permissions.microphone
                if permission == .notDetermined {
                    NSApp.activate(ignoringOtherApps: true)
                    AVCaptureDevice.requestAccess(for: camera ? .video : .audio) { _ in finish() }
                    return
                }
                if permission == .denied { self.openSettings(urlString: target.settingsURL) }
            case .speech:
                if state.permissions.speech == .notDetermined {
                    NSApp.activate(ignoringOtherApps: true)
                    SFSpeechRecognizer.requestAuthorization { _ in finish() }
                    return
                }
                if state.permissions.speech == .denied { self.openSettings(urlString: target.settingsURL) }
            case .accessibility:
                NSApp.activate(ignoringOtherApps: true)
                let options = ["AXTrustedCheckOptionPrompt": true] as CFDictionary
                _ = AXIsProcessTrustedWithOptions(options)
                let trusted = AXIsProcessTrusted() && CGPreflightPostEventAccess()
                if !trusted && mode != .prompt {
                    self.openSettings(urlString: target.settingsURL)
                }
            case .cameraExtension:
                if state.extensionStatus == .needsApproval {
                    self.openSettings(urlString: target.settingsURL)
                } else if state.permissions.cameraGranted && CameraExtensionActivationGuard.canActivate(state.extensionStatus) {
                    // Hold completion until OSSystemExtensionRequestDelegate finishes, fails, or requests approval.
                    self.requestActivation(completion: finish)
                    return
                }
            }
            finish()
        }
    }

    @MainActor
    private func openSettings(urlString: String) {
        guard let url = URL(string: urlString), NSWorkspace.shared.open(url) else {
            onWarning?("Warning: could not open System Settings for \(urlString)")
            return
        }
    }

    @MainActor
    func recheckCameraAccess() {
        if !stopped, let bridgeController, bridgeController.subscriberCount > 0, !bridgeController.isCapturing,
           AVCaptureDevice.authorizationStatus(for: .video) == .authorized {
            bridgeController.updateSubscriberCount(bridgeController.subscriberCount)
        }
    }

    private func requestActivation(completion: @escaping @Sendable () -> Void) {
        let req = OSSystemExtensionRequest.activationRequest(
            forExtensionWithIdentifier: CameraBridgeConstants.extensionBundleIdentifier,
            queue: extensionQueue
        )
        req.delegate = self
        let previous = stateLock.withLock { () -> (@Sendable () -> Void)? in
            let prev = pendingExtensionCompletion
            pendingExtensionCompletion = completion
            activeExtensionRequest = req
            return prev
        }
        previous?()
        setActivation(.activating)
        OSSystemExtensionManager.shared.submitRequest(req)
    }

    private func completePendingExtensionSetup(for request: OSSystemExtensionRequest? = nil) {
        let cb = stateLock.withLock { () -> (@Sendable () -> Void)? in
            if let request, let active = activeExtensionRequest, active !== request {
                return nil
            }
            activeExtensionRequest = nil
            let current = pendingExtensionCompletion
            pendingExtensionCompletion = nil
            return current
        }
        cb?()
    }

    private func isActiveRequest(_ request: OSSystemExtensionRequest) -> Bool {
        stateLock.withLock {
            guard let active = activeExtensionRequest else { return true }
            return active === request
        }
    }

    @MainActor
    func stop() {
        stopped = true
        completePendingExtensionSetup()
        bridgeController?.shutdown()
        sinkBackend?.stopObserving()
    }

    // MARK: - OSSystemExtensionRequestDelegate

    func request(
        _ request: OSSystemExtensionRequest,
        actionForReplacingExtension existing: OSSystemExtensionProperties,
        withExtension ext: OSSystemExtensionProperties
    ) -> OSSystemExtensionRequest.ReplacementAction {
        _ = (request, existing, ext)
        return .replace
    }

    func requestNeedsUserApproval(_ request: OSSystemExtensionRequest) {
        guard isActiveRequest(request) else { return }
        setActivation(.needsApproval)
        onWarning?("owo-speak camera extension awaiting user approval in System Settings -> Login Items & Extensions.")
        completePendingExtensionSetup(for: request)
    }

    func request(_ request: OSSystemExtensionRequest, didFinishWithResult result: OSSystemExtensionRequest.Result) {
        guard isActiveRequest(request) else { return }
        switch result {
        case .completed:
            setActivation(sinkBackend?.isVirtualDevicePresent == true ? .active : .activating)
        case .willCompleteAfterReboot:
            setActivation(.restartRequired)
            onWarning?("owo-speak camera extension update will complete after reboot.")
        @unknown default:
            setActivation(.activationFailed)
        }
        completePendingExtensionSetup(for: request)
    }

    func request(_ request: OSSystemExtensionRequest, didFailWithError error: any Error) {
        guard isActiveRequest(request) else { return }
        setActivation(.activationFailed)
        onWarning?("Warning: owo-speak camera extension request failed: \(error)")
        completePendingExtensionSetup(for: request)
    }

    // MARK: - Helpers

    private func setActivation(_ status: CameraExtensionStatus) {
        let callback = stateLock.withLock {
            activation = status
            return _onStatusChanged
        }
        if let callback { DispatchQueue.main.async { callback() } }
    }
}
