import Accelerate
@preconcurrency import AVFoundation
import CoreML
import Darwin
import Foundation
@preconcurrency import Speech

/// Audio chunk captured from `AVAudioEngine` or injected via `speak.inject` WAV fixtures.
public struct AudioFrame: Sendable, Equatable {
    public let samples: [Float]
    public let sampleRateHz: Int
    public let rmsBands: [Float]
    public let speechDetected: Bool

    public init(samples: [Float], sampleRateHz: Int = 16_000) {
        self.samples = samples
        self.sampleRateHz = sampleRateHz
        let analysis = VoiceActivityDetector.analyze(samples: samples)
        self.rmsBands = analysis.rmsBands
        self.speechDetected = analysis.speechDetected
    }

    public init(samples: [Float], sampleRateHz: Int, rmsBands: [Float], speechDetected: Bool) {
        self.samples = samples
        self.sampleRateHz = sampleRateHz
        self.rmsBands = SpeakState.normalizedBands32(rmsBands)
        self.speechDetected = speechDetected
    }
}

/// Pure energy-based 32-band RMS spectrum (`rms.f32x32.v1`) & voice activity detector.
public enum VoiceActivityDetector {
    public static let defaultBandCount = RmsShmSlot.bandCount

    public struct Analysis: Sendable, Equatable {
        public let rmsBands: [Float]
        public let peakRMS: Float
        public let speechDetected: Bool
    }

    public static func analyze(
        samples: [Float],
        threshold: Float = 0.015,
        bandCount: Int = VoiceActivityDetector.defaultBandCount
    ) -> Analysis {
        let count = max(1, bandCount)
        guard !samples.isEmpty else {
            return Analysis(rmsBands: [Float](repeating: 0.0, count: count), peakRMS: 0.0, speechDetected: false)
        }
        var bands = [Float](repeating: 0.0, count: count)
        var peak: Float = 0.0
        let total = samples.count
        for bandIdx in 0..<count {
            let start = (bandIdx * total) / count
            let rawEnd = ((bandIdx + 1) * total) / count
            let end = max(start + 1, rawEnd)
            let clampedStart = min(start, total - 1)
            let clampedEnd = min(end, total)
            guard clampedStart < clampedEnd else { continue }
            var sumSq: Float = 0.0
            for idx in clampedStart..<clampedEnd {
                let raw = samples[idx]
                let s = raw.isFinite ? raw : 0.0
                sumSq += s * s
            }
            let rms = sqrt(sumSq / Float(clampedEnd - clampedStart))
            let clamped = rms.isFinite ? min(max(rms, 0.0), 1.0) : 0.0
            bands[bandIdx] = clamped
            if clamped > peak { peak = clamped }
        }
        return Analysis(rmsBands: bands, peakRMS: peak, speechDetected: peak >= threshold)
    }

    /// Log-spaced voice band edges (Hz) for full-band Parseval FFT energy integration.
    public static let voiceBandEdgesHz: [(low: Double, high: Double)] = [
        (80.0, 180.0),
        (180.0, 320.0),
        (320.0, 550.0),
        (550.0, 950.0),
        (950.0, 1_600.0),
        (1_600.0, 2_500.0),
        (2_500.0, 4_000.0),
        (4_000.0, 7_000.0),
    ]

    private final class FFTSetupBox: @unchecked Sendable {
        let setup: FFTSetup?
        init(log2N: vDSP_Length) {
            self.setup = vDSP_create_fftsetup(log2N, FFTRadix(kFFTRadix2))
        }
        deinit {
            if let setup {
                vDSP_destroy_fftsetup(setup)
            }
        }
    }

    private static let fftLog2N: vDSP_Length = 10
    private static let fftSize: Int = 1_024
    private static let sharedFFTSetup = FFTSetupBox(log2N: fftLog2N)
    private static let fullHannWindow: (weights: [Float], powerSum: Double) = {
        let n = fftSize
        let invDenom = Float(max(1, n - 1))
        var weights = [Float](repeating: 0.0, count: n)
        var powerSum = 0.0
        for i in 0..<n {
            let w = 0.5 * (1.0 - cos((2.0 * Float.pi * Float(i)) / invDenom))
            weights[i] = w
            powerSum += Double(w) * Double(w)
        }
        return (weights, powerSum)
    }()

    /// Extracts 8 voice-range perceptual dB (`-60 dB..-14 dB` -> `0..1`, gamma `0.75`) spectral bands
    /// via full-band Parseval integration on overlapping 1024-point Hann-windowed real FFTs (`vDSP_fft_zrip`)
    /// covering the full callback buffer (preserving exact single-window calibration for `<= 1024` samples).
    public static func extractVisualBands8(samples: [Float], sampleRateHz: Int) -> [Float] {
        guard samples.count >= 8, sampleRateHz >= 8_000, let fftSetup = sharedFFTSetup.setup else {
            return [Float](repeating: 0.0, count: 8)
        }

        let n = fftSize
        let halfN = n / 2
        let binHz = Double(sampleRateHz) / Double(n)
        let bandBinRanges: [(lo: Int, hi: Int)] = voiceBandEdgesHz.map { range in
            let loBin = max(1, Int(floor(range.low / binHz)))
            let rawHiBin = Int(floor(range.high / binHz))
            let hiBin = min(halfN, max(loBin + 1, rawHiBin))
            return (loBin, hiBin)
        }

        var windowed = [Float](repeating: 0.0, count: n)
        var real = [Float](repeating: 0.0, count: halfN)
        var imag = [Float](repeating: 0.0, count: halfN)
        var magSq = [Float](repeating: 0.0, count: halfN)
        var peakBandEnergy = [Double](repeating: 0.0, count: 8)

        func accumulateWindow(startIdx: Int, windowCount: Int, usePrecomputedHann: Bool) {
            let windowPowerSum: Double
            if usePrecomputedHann {
                let weights = fullHannWindow.weights
                for i in 0..<n {
                    let raw = samples[startIdx + i]
                    let s = raw.isFinite ? raw : 0.0
                    windowed[i] = s * weights[i]
                }
                windowPowerSum = fullHannWindow.powerSum
            } else {
                let invDenom = Float(max(1, windowCount - 1))
                var powerSum = 0.0
                for i in 0..<windowCount {
                    let raw = samples[startIdx + i]
                    let s = raw.isFinite ? raw : 0.0
                    let w = 0.5 * (1.0 - cos((2.0 * Float.pi * Float(i)) / invDenom))
                    windowed[i] = s * w
                    powerSum += Double(w) * Double(w)
                }
                windowPowerSum = powerSum
            }
            guard windowPowerSum > 1e-9 else { return }

            for j in 0..<halfN {
                real[j] = windowed[2 * j]
                imag[j] = windowed[2 * j + 1]
            }

            real.withUnsafeMutableBufferPointer { realBuf in
                imag.withUnsafeMutableBufferPointer { imagBuf in
                    guard let realBase = realBuf.baseAddress, let imagBase = imagBuf.baseAddress else { return }
                    var split = DSPSplitComplex(realp: realBase, imagp: imagBase)
                    vDSP_fft_zrip(fftSetup, &split, 1, fftLog2N, FFTDirection(FFT_FORWARD))
                    vDSP_zvmags(&split, 1, &magSq, 1, vDSP_Length(halfN))
                }
            }

            // `vDSP_fft_zrip` scales DFT bins by 2x, so one-sided Parseval RMS-squared per bin k is:
            // `magSq[k] / (2 * N * sum(w^2))`.
            let parsevalScale = 1.0 / (2.0 * Double(n) * windowPowerSum)
            for bandIdx in 0..<bandBinRanges.count {
                let (loBin, hiBin) = bandBinRanges[bandIdx]
                guard loBin < halfN, loBin < hiBin else { continue }
                var bandEnergy = 0.0
                for bin in loBin..<hiBin {
                    bandEnergy += Double(magSq[bin]) * parsevalScale
                }
                if bandEnergy > peakBandEnergy[bandIdx] {
                    peakBandEnergy[bandIdx] = bandEnergy
                }
            }
        }

        if samples.count <= n {
            accumulateWindow(startIdx: 0, windowCount: samples.count, usePrecomputedHann: samples.count == n)
        } else {
            // Slide 50%-overlapped 1024-sample Hann windows across the full tap buffer (bounded for huge inputs)
            // and always cover the trailing 1024 samples so short syllables anywhere in the callback animate the meter.
            let lastStart = samples.count - n
            let hop = max(n / 2, lastStart / 63)
            var offset = 0
            while offset < lastStart {
                accumulateWindow(startIdx: offset, windowCount: n, usePrecomputedHann: true)
                offset += hop
            }
            accumulateWindow(startIdx: lastStart, windowCount: n, usePrecomputedHann: true)
        }

        let minDb = -60.0
        let maxDb = -14.0
        let dbSpan = maxDb - minDb
        var out = [Float](repeating: 0.0, count: 8)
        for bandIdx in 0..<8 {
            let bandRMS = sqrt(max(0.0, peakBandEnergy[bandIdx]))
            guard bandRMS > 1e-6 else {
                out[bandIdx] = 0.0
                continue
            }
            // Gentle +0..+6 dB upper-formant tilt compensates natural vocal spectral roll-off.
            let tiltDb = (Double(bandIdx) / 7.0) * 6.0
            let db = 20.0 * log10(bandRMS) + tiltDb
            let normalized = min(max((db - minDb) / dbSpan, 0.0), 1.0)
            let gammaShaped = normalized > 0.0 ? pow(normalized, 0.75) : 0.0
            out[bandIdx] = Float(gammaShaped)
        }
        return out
    }

    /// Expands 8 visual spectral bands into 32 `rms.f32x32.v1` SHM bands (4 slots per bar) so `SpeakState.normalizedBands` recovers them verbatim.
    public static func expandBands8To32(_ bands8: [Float]) -> [Float] {
        var out = [Float](repeating: 0.0, count: defaultBandCount)
        let barCount = min(8, bands8.count)
        for barIdx in 0..<barCount {
            let v = bands8[barIdx]
            let clamped = v.isFinite ? min(max(v, 0.0), 1.0) : 0.0
            let base = barIdx * 4
            for offset in 0..<4 where (base + offset) < out.count {
                out[base + offset] = clamped
            }
        }
        return out
    }
}

/// Safe in-process PCM16 / Float32 WAV parser and test fixture encoder (zero mic or OS TCC).
public enum WavFixtureLoader {
    public enum WavError: Error, Sendable, Equatable {
        case invalidHeader(String)
        case unsupportedFormat(String)
    }

    public static let maxFixtureBytes = 32 * 1024 * 1024

    public static func load(fromPath path: String) throws -> AudioFrame {
        try validateSafeFilePath(path)
        let data = try SpeakVault.safeReadNoFollow(at: URL(fileURLWithPath: path), maxBytes: maxFixtureBytes)
        return try parse(data: data)
    }

    public static func parse(data rawData: Data) throws -> AudioFrame {
        // Normalize non-zero slice indices so chunk slicing is always bounds-safe.
        let data = rawData.startIndex == 0 ? rawData : Data(rawData)
        guard data.count >= 44 else {
            throw WavError.invalidHeader("WAV shorter than 44 bytes")
        }
        guard data.prefix(4) == Data("RIFF".utf8), data.subdata(in: 8..<12) == Data("WAVE".utf8) else {
            throw WavError.invalidHeader("missing RIFF/WAVE header")
        }

        var cursor = 12
        var audioFormat: UInt16 = 0
        var channels: UInt16 = 0
        var sampleRate: UInt32 = 0
        var bitsPerSample: UInt16 = 0
        var pcmBytes: Data?

        while cursor + 8 <= data.count {
            let chunkID = String(data: data.subdata(in: cursor..<(cursor + 4)), encoding: .ascii) ?? ""
            let chunkSize = Int(readUInt32LE(data, at: cursor + 4))
            let bodyStart = cursor + 8
            guard chunkSize >= 0, bodyStart <= data.count, chunkSize <= data.count - bodyStart else {
                throw WavError.invalidHeader("truncated chunk '\(chunkID)'")
            }
            let bodyEnd = bodyStart + chunkSize

            if chunkID == "fmt " {
                guard chunkSize >= 16 else {
                    throw WavError.invalidHeader("fmt chunk shorter than 16 bytes")
                }
                audioFormat = readUInt16LE(data, at: bodyStart)
                channels = readUInt16LE(data, at: bodyStart + 2)
                sampleRate = readUInt32LE(data, at: bodyStart + 4)
                bitsPerSample = readUInt16LE(data, at: bodyStart + 14)
            } else if chunkID == "data" {
                pcmBytes = data.subdata(in: bodyStart..<bodyEnd)
            }

            cursor = bodyEnd + (chunkSize % 2)
        }

        guard let raw = pcmBytes, channels >= 1, channels <= 8, (8_000...384_000).contains(sampleRate) else {
            throw WavError.invalidHeader("missing valid fmt or data chunk")
        }

        let monoSamples: [Float]
        if audioFormat == 1 && bitsPerSample == 16 {
            let frameStride = Int(channels) * 2
            let frameCount = raw.count / frameStride
            var out = [Float]()
            out.reserveCapacity(frameCount)
            for idx in 0..<frameCount {
                let offset = idx * frameStride
                let lo = UInt16(raw[offset])
                let hi = UInt16(raw[offset + 1]) << 8
                let sample = Int16(bitPattern: lo | hi)
                out.append(Float(sample) / 32_768.0)
            }
            monoSamples = out
        } else if audioFormat == 3 && bitsPerSample == 32 {
            let frameStride = Int(channels) * 4
            let frameCount = raw.count / frameStride
            var out = [Float]()
            out.reserveCapacity(frameCount)
            for idx in 0..<frameCount {
                let offset = idx * frameStride
                let f = Float(bitPattern: readUInt32LE(raw, at: offset))
                out.append(f.isFinite ? min(max(f, -1.0), 1.0) : 0.0)
            }
            monoSamples = out
        } else {
            throw WavError.unsupportedFormat("audioFormat=\(audioFormat) bitsPerSample=\(bitsPerSample)")
        }

        return AudioFrame(samples: monoSamples, sampleRateHz: Int(sampleRate))
    }

    /// Encodes mono 16-bit PCM WAV data for deterministic fixtures and tests.
    public static func encodePCM16(samples: [Float], sampleRateHz: Int = 16_000) -> Data {
        let dataSize = UInt32(samples.count * 2)
        let riffSize = UInt32(36) + dataSize
        var out = Data(capacity: 44 + Int(dataSize))
        out.append(Data("RIFF".utf8))
        appendUInt32LE(&out, riffSize)
        out.append(Data("WAVE".utf8))
        out.append(Data("fmt ".utf8))
        appendUInt32LE(&out, 16)
        appendUInt16LE(&out, 1)
        appendUInt16LE(&out, 1)
        appendUInt32LE(&out, UInt32(sampleRateHz))
        appendUInt32LE(&out, UInt32(sampleRateHz * 2))
        appendUInt16LE(&out, 2)
        appendUInt16LE(&out, 16)
        out.append(Data("data".utf8))
        appendUInt32LE(&out, dataSize)
        for sample in samples {
            let finite = sample.isFinite ? sample : 0.0
            let clamped = min(max(finite, -1.0), 1.0)
            let pcm = Int16(clamping: Int(clamped * 32_767.0))
            appendUInt16LE(&out, UInt16(bitPattern: pcm))
        }
        return out
    }

    private static func readUInt16LE(_ data: Data, at offset: Int) -> UInt16 {
        UInt16(data[offset]) | (UInt16(data[offset + 1]) << 8)
    }

    private static func readUInt32LE(_ data: Data, at offset: Int) -> UInt32 {
        UInt32(data[offset])
            | (UInt32(data[offset + 1]) << 8)
            | (UInt32(data[offset + 2]) << 16)
            | (UInt32(data[offset + 3]) << 24)
    }

    private static func appendUInt16LE(_ data: inout Data, _ value: UInt16) {
        var le = value.littleEndian
        withUnsafeBytes(of: &le) { data.append(contentsOf: $0) }
    }

    private static func appendUInt32LE(_ data: inout Data, _ value: UInt32) {
        var le = value.littleEndian
        withUnsafeBytes(of: &le) { data.append(contentsOf: $0) }
    }
}

/// Injectable audio capture boundary keeping `AVAudioEngine` strictly at the live macOS edge.
public protocol AudioCaptureSource: Sendable {
    var lastCapturedSampleRateHz: Int { get }
    func prewarm()
    func startCapture(onFrame: @escaping @Sendable (AudioFrame) -> Void) throws
    func stopCapture() -> [Float]
    func discardCapture()
    func evictIdle()
}

public extension AudioCaptureSource {
    var lastCapturedSampleRateHz: Int { 16_000 }
    func prewarm() {}
    func discardCapture() { _ = stopCapture() }
    func evictIdle() {}
}

public enum AudioCaptureError: Error, Sendable, Equatable, CustomStringConvertible {
    case noInputDevice
    case permissionDenied

    public var description: String {
        switch self {
        case .noInputDevice:
            return "No active microphone input format available (check System Settings -> Privacy & Security -> Microphone)."
        case .permissionDenied:
            return "Microphone permission is not authorized (grant access in System Settings -> Privacy & Security -> Microphone)."
        }
    }
}

/// Internal low-level engine seam enabling deterministic headless tests of `AVAudioEngineCaptureSource` without OS mic TCC.
protocol AudioCaptureEngineDriver: AnyObject, Sendable {
    func setConfigurationChangeHandler(_ handler: @escaping @Sendable () -> Void)
    func prepare() throws -> Int
    func start(onBuffer: @escaping @Sendable ([Float], Int) -> Void) throws -> Int
    func stopAndKeepWarm()
    func reset()
}

/// Live macOS `AVAudioEngine` driver that lazily creates, pre-warms, and reuses the AudioUnit graph across sessions.
/// All calls are serialized by `AVAudioEngineCaptureSource.engineLock`; never locks inside notification callbacks.
private final class LiveAVAudioEngineDriver: AudioCaptureEngineDriver, @unchecked Sendable {
    private var engine: AVAudioEngine?
    private var configObserver: NSObjectProtocol?
    private var onConfigChange: (@Sendable () -> Void)?
    private var isPrepared = false
    private var isTapInstalled = false

    deinit {
        reset()
    }

    func setConfigurationChangeHandler(_ handler: @escaping @Sendable () -> Void) {
        onConfigChange = handler
    }

    func prepare() throws -> Int {
        // Defense-in-depth for action-time TCC: never touch AVAudioEngine.inputNode until mic access is authorized.
        guard AVCaptureDevice.authorizationStatus(for: .audio) == .authorized else {
            return 0
        }
        let audioEngine = ensureEngine()
        let format = audioEngine.inputNode.outputFormat(forBus: 0)
        guard format.sampleRate > 0, format.channelCount > 0 else {
            reset()
            throw AudioCaptureError.noInputDevice
        }
        if !isPrepared {
            audioEngine.prepare()
            isPrepared = true
        }
        return Int(format.sampleRate.rounded())
    }

    func start(onBuffer: @escaping @Sendable ([Float], Int) -> Void) throws -> Int {
        let reusedExisting = (engine != nil)
        do {
            return try startEngine(onBuffer: onBuffer)
        } catch AudioCaptureError.permissionDenied {
            throw AudioCaptureError.permissionDenied
        } catch {
            // If a previously cached warm engine went stale (e.g., audio route switch), rebuild once cleanly.
            reset()
            guard reusedExisting else { throw error }
            do {
                return try startEngine(onBuffer: onBuffer)
            } catch {
                reset()
                throw error
            }
        }
    }

    func stopAndKeepWarm() {
        guard let audioEngine = engine else { return }
        // Stop hardware I/O first so in-flight tap renders complete before detaching the bus tap.
        audioEngine.stop()
        if isTapInstalled {
            audioEngine.inputNode.removeTap(onBus: 0)
            isTapInstalled = false
        }
        // Keep the CoreAudio graph allocated/prepared for fast warm start on the next dictation.
        audioEngine.prepare()
        isPrepared = true
    }

    func reset() {
        if let observer = configObserver {
            NotificationCenter.default.removeObserver(observer)
            configObserver = nil
        }
        if let audioEngine = engine {
            audioEngine.stop()
            if isTapInstalled {
                audioEngine.inputNode.removeTap(onBus: 0)
                isTapInstalled = false
            }
            audioEngine.reset()
            engine = nil
        }
        isPrepared = false
    }

    private func ensureEngine() -> AVAudioEngine {
        if let existing = engine {
            return existing
        }
        let fresh = AVAudioEngine()
        // Capture handler by value so CoreAudio's notification thread never acquires a driver lock or tears down AVAudioEngine inline.
        let handler = onConfigChange
        let observer = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange,
            object: fresh,
            queue: nil
        ) { _ in
            handler?()
        }
        self.engine = fresh
        self.configObserver = observer
        self.isPrepared = false
        self.isTapInstalled = false
        return fresh
    }

    private func startEngine(onBuffer: @escaping @Sendable ([Float], Int) -> Void) throws -> Int {
        // Defense-in-depth: fail closed before touching AVAudioEngine.inputNode so unguarded callers never trigger surprise TCC prompts.
        guard AVCaptureDevice.authorizationStatus(for: .audio) == .authorized else {
            throw AudioCaptureError.permissionDenied
        }
        let audioEngine = ensureEngine()
        let input = audioEngine.inputNode
        let format = input.outputFormat(forBus: 0)
        guard format.sampleRate > 0, format.channelCount > 0 else {
            throw AudioCaptureError.noInputDevice
        }
        let sampleRate = Int(format.sampleRate.rounded())
        if isTapInstalled {
            input.removeTap(onBus: 0)
            isTapInstalled = false
        }

        // Passing `format: nil` adopts bus 0's native format without risking a format-mismatch ObjC exception on device switch.
        input.installTap(onBus: 0, bufferSize: 1_024, format: nil) { buffer, _ in
            let samples = AVAudioEngineCaptureSource.extractMonoSamples(from: buffer)
            guard !samples.isEmpty else { return }
            let bufferRate = buffer.format.sampleRate > 0 ? Int(buffer.format.sampleRate.rounded()) : sampleRate
            onBuffer(samples, bufferRate)
        }
        isTapInstalled = true

        // Always prepare after installing the tap (including warm reuse) so the graph updates its tap connection before start.
        audioEngine.prepare()
        isPrepared = true
        try audioEngine.start()
        return sampleRate
    }
}

/// One-shot generation-guarded timer slot (must be mutated only under its owner's lock).
private struct IdleTimerSlot {
    private var timer: DispatchSourceTimer?
    private(set) var generation: UInt64 = 0

    mutating func cancel() -> DispatchSourceTimer? {
        generation &+= 1
        let existing = timer
        timer = nil
        return existing
    }

    mutating func schedule(
        delaySeconds: TimeInterval,
        queue: DispatchQueue,
        maxLeewayMs: Int = 500,
        handler: @escaping @Sendable (_ expectedGeneration: UInt64) -> Void
    ) -> DispatchSourceTimer? {
        let previous = cancel()
        guard delaySeconds.isFinite, delaySeconds > 0 else {
            return previous
        }
        // Clamp finite delay to 24h in Double before Int conversion to prevent Double->Int overflow traps.
        let safeDelay = min(delaySeconds, 86_400.0)
        let boundedMaxLeeway = Double(max(1, maxLeewayMs))
        let minLeeway = min(10.0, boundedMaxLeeway)
        let leewayMs = Int(min(boundedMaxLeeway, max(minLeeway, safeDelay * 100.0)))
        let expectedGen = generation
        let next = DispatchSource.makeTimerSource(queue: queue)
        next.schedule(
            deadline: .now() + safeDelay,
            repeating: .never,
            leeway: .milliseconds(leewayMs)
        )
        next.setEventHandler {
            handler(expectedGen)
        }
        timer = next
        next.resume()
        return previous
    }
}

/// Live macOS `AVAudioEngine` microphone capture source (only started in live non-headless capture).
public final class AVAudioEngineCaptureSource: AudioCaptureSource, @unchecked Sendable {
    // shortcut: bounded 50 ms stop flush waking on first trailing tap, replace with tap-timestamp drain if AUHAL trailing syllables ever clip.
    public static let defaultStopFlushGraceSeconds: TimeInterval = 0.05
    public static let defaultIdleEvictionSeconds: TimeInterval = 60.0
    /// Coalesce delay before restarting `AVAudioEngine` after a mid-capture configuration change burst.
    public static let defaultMidCaptureRecoveryDelaySeconds: TimeInterval = 0.05
    /// Maximum consecutive mid-capture route-change restart attempts before failing closed (reset after sustained healthy audio).
    public static let defaultMaxMidCaptureRecoveryAttempts: Int = 5
    private static let healthyFramesToResetRecoveryBudget: Int = 5

    private static let deliveryQueueKey = DispatchSpecificKey<UInt8>()
    private let engineLock = NSLock()
    private let lock = NSLock()
    private let deliveryQueue: DispatchQueue
    private let evictionQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.audio-idle-evict", qos: .utility)
    private let recoveryQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.audio-route-recovery", qos: .userInitiated)
    private let driver: any AudioCaptureEngineDriver
    private let stopFlushGraceSeconds: TimeInterval
    private let idleEvictionSeconds: TimeInterval
    private let midCaptureRecoveryDelaySeconds: TimeInterval
    private let maxMidCaptureRecoveryAttempts: Int
    private var capturedSamples: [Float] = []
    private var _lastCapturedSampleRateHz: Int = 16_000
    private var sessionSampleRateHz: Int = 0
    private var sessionID: UInt64 = 0
    private var isCapturing = false
    private var isPrepared = false
    private var needsReset = false
    private var activeFrameHandler: (@Sendable (AudioFrame) -> Void)?
    private var stopFlushWaiter: DispatchSemaphore?
    private var midCaptureRecoveryAttempts: Int = 0
    private var healthyFramesSinceRecovery: Int = 0
    private var idleTimer = IdleTimerSlot()
    private var recoveryTimer = IdleTimerSlot()

    public convenience init() {
        self.init(
            driver: LiveAVAudioEngineDriver(),
            stopFlushGraceSeconds: Self.defaultStopFlushGraceSeconds,
            idleEvictionSeconds: Self.defaultIdleEvictionSeconds,
            midCaptureRecoveryDelaySeconds: Self.defaultMidCaptureRecoveryDelaySeconds,
            maxMidCaptureRecoveryAttempts: Self.defaultMaxMidCaptureRecoveryAttempts
        )
    }

    internal init(
        driver: any AudioCaptureEngineDriver,
        stopFlushGraceSeconds: TimeInterval = defaultStopFlushGraceSeconds,
        idleEvictionSeconds: TimeInterval = defaultIdleEvictionSeconds,
        midCaptureRecoveryDelaySeconds: TimeInterval = defaultMidCaptureRecoveryDelaySeconds,
        maxMidCaptureRecoveryAttempts: Int = defaultMaxMidCaptureRecoveryAttempts
    ) {
        let queue = DispatchQueue(label: "dev.owo-workshop.owo-speak.audio-delivery")
        queue.setSpecific(key: Self.deliveryQueueKey, value: 1)
        self.deliveryQueue = queue
        self.driver = driver
        self.stopFlushGraceSeconds = max(0.0, stopFlushGraceSeconds)
        self.idleEvictionSeconds = idleEvictionSeconds.isFinite ? max(0.0, idleEvictionSeconds) : 0.0
        self.midCaptureRecoveryDelaySeconds = midCaptureRecoveryDelaySeconds.isFinite
            ? max(0.0, midCaptureRecoveryDelaySeconds)
            : Self.defaultMidCaptureRecoveryDelaySeconds
        self.maxMidCaptureRecoveryAttempts = max(0, maxMidCaptureRecoveryAttempts)
        driver.setConfigurationChangeHandler { [weak self] in
            // Mark lazily without touching engineLock or deallocating AVAudioEngine on CoreAudio's notification thread.
            guard let self else { return }
            let scheduled: (DispatchSourceTimer?, UInt64?) = self.lock.withLock {
                self.needsReset = true
                guard self.isCapturing,
                      self.midCaptureRecoveryAttempts < self.maxMidCaptureRecoveryAttempts
                else {
                    return (nil, nil)
                }
                return self.scheduleMidCaptureRecoveryLocked(expectedSession: self.sessionID)
            }
            self.dispatchScheduledRecovery(scheduled)
        }
    }

    deinit {
        let (timer, recTimer): (DispatchSourceTimer?, DispatchSourceTimer?) = lock.withLock {
            (idleTimer.cancel(), recoveryTimer.cancel())
        }
        timer?.cancel()
        recTimer?.cancel()
        _ = stopCaptureInternal(flushTrailingAudio: false, scheduleIdleEviction: false)
        driver.reset()
    }

    /// Linearly resamples mono PCM when a mid-capture route switch changes hardware sample rate
    /// (e.g., AirPods 48 kHz A2DP -> 16 kHz HFP) so one capture session never mixes mismatched sample rates.
    internal static func resampleLinear(_ samples: [Float], fromRateHz: Int, toRateHz: Int) -> [Float] {
        guard !samples.isEmpty,
              fromRateHz >= 8_000, toRateHz >= 8_000,
              fromRateHz != toRateHz
        else {
            return samples
        }
        let ratio = Double(fromRateHz) / Double(toRateHz)
        let outputCount = max(1, Int((Double(samples.count) * Double(toRateHz) / Double(fromRateHz)).rounded()))
        guard samples.count > 1 else {
            return [Float](repeating: samples[0].isFinite ? samples[0] : 0.0, count: outputCount)
        }
        let maxIndex = samples.count - 1
        var out = [Float]()
        out.reserveCapacity(outputCount)
        for i in 0..<outputCount {
            let srcPos = Double(i) * ratio
            let lo = min(maxIndex, Int(srcPos))
            let hi = min(maxIndex, lo + 1)
            let frac = Float(srcPos - Double(lo))
            let s0 = samples[lo].isFinite ? samples[lo] : 0.0
            let s1 = samples[hi].isFinite ? samples[hi] : 0.0
            out.append(s0 + (s1 - s0) * frac)
        }
        return out
    }

    /// Extracts mono Float32 samples from Float32, Int16, or Int32 PCM tap buffers (interleaved or non-interleaved),
    /// selecting the highest AC-variance channel when `channelCount > 1` so channel 1+ mics work without DC-offset bias.
    internal static func extractMonoSamples(from buffer: AVAudioPCMBuffer) -> [Float] {
        let count = Int(buffer.frameLength)
        guard count > 0 else { return [] }
        let channelCount = max(1, Int(buffer.format.channelCount))
        let isInterleaved = buffer.format.isInterleaved
        let bufferList = UnsafeMutableAudioBufferListPointer(buffer.mutableAudioBufferList)
        guard !bufferList.isEmpty else { return [] }

        if let floatData = buffer.floatChannelData {
            return extractBestChannel(
                channelData: floatData,
                frameCount: count,
                channelCount: channelCount,
                isInterleaved: isInterleaved,
                bufferList: bufferList
            ) { raw in
                raw.isFinite ? raw : 0.0
            }
        }
        if let int16Data = buffer.int16ChannelData {
            let scale: Float = 1.0 / 32_768.0
            return extractBestChannel(
                channelData: int16Data,
                frameCount: count,
                channelCount: channelCount,
                isInterleaved: isInterleaved,
                bufferList: bufferList
            ) { raw in
                min(max(Float(raw) * scale, -1.0), 1.0)
            }
        }
        if let int32Data = buffer.int32ChannelData {
            let scale: Double = 1.0 / 2_147_483_648.0
            return extractBestChannel(
                channelData: int32Data,
                frameCount: count,
                channelCount: channelCount,
                isInterleaved: isInterleaved,
                bufferList: bufferList
            ) { raw in
                min(max(Float(Double(raw) * scale), -1.0), 1.0)
            }
        }
        return []
    }

    private static func extractBestChannel<Sample>(
        channelData: UnsafePointer<UnsafeMutablePointer<Sample>>,
        frameCount: Int,
        channelCount: Int,
        isInterleaved: Bool,
        bufferList: UnsafeMutableAudioBufferListPointer,
        convert: (Sample) -> Float
    ) -> [Float] {
        let sampleStride = MemoryLayout<Sample>.stride
        let invCount = 1.0 / Double(frameCount)
        if isInterleaved && channelCount > 1 {
            let (totalSamples, overflow1) = frameCount.multipliedReportingOverflow(by: channelCount)
            let (requiredBytes, overflow2) = totalSamples.multipliedReportingOverflow(by: sampleStride)
            guard !overflow1, !overflow2,
                  bufferList[0].mData != nil,
                  Int(bufferList[0].mDataByteSize) >= requiredBytes
            else {
                return []
            }
            let raw = UnsafeBufferPointer(start: channelData[0], count: totalSamples)
            var sums = [Double](repeating: 0.0, count: channelCount)
            for idx in 0..<frameCount {
                let base = idx * channelCount
                for ch in 0..<channelCount {
                    sums[ch] += Double(convert(raw[base + ch]))
                }
            }
            let means = sums.map { $0 * invCount }
            var acEnergies = [Double](repeating: 0.0, count: channelCount)
            for idx in 0..<frameCount {
                let base = idx * channelCount
                for ch in 0..<channelCount {
                    let centered = Double(convert(raw[base + ch])) - means[ch]
                    acEnergies[ch] += centered * centered
                }
            }
            var bestChannel = 0
            for ch in 1..<channelCount where acEnergies[ch] > acEnergies[bestChannel] {
                bestChannel = ch
            }
            var mono = [Float]()
            mono.reserveCapacity(frameCount)
            for idx in 0..<frameCount {
                mono.append(convert(raw[idx * channelCount + bestChannel]))
            }
            return mono
        }

        let availableChannels = min(channelCount, bufferList.count)
        let (requiredBytes, overflow) = frameCount.multipliedReportingOverflow(by: sampleStride)
        guard availableChannels >= 1, !overflow else { return [] }

        var bestChannel = -1
        var bestAcEnergy = -1.0
        for ch in 0..<availableChannels {
            guard bufferList[ch].mData != nil, Int(bufferList[ch].mDataByteSize) >= requiredBytes else { continue }
            if availableChannels == 1 {
                bestChannel = ch
                break
            }
            let ptr = UnsafeBufferPointer(start: channelData[ch], count: frameCount)
            var sum = 0.0
            for idx in 0..<frameCount {
                sum += Double(convert(ptr[idx]))
            }
            let mean = sum * invCount
            var acEnergy = 0.0
            for idx in 0..<frameCount {
                let centered = Double(convert(ptr[idx])) - mean
                acEnergy += centered * centered
            }
            if acEnergy > bestAcEnergy {
                bestAcEnergy = acEnergy
                bestChannel = ch
            }
        }
        guard bestChannel >= 0 else { return [] }

        let ptr = UnsafeBufferPointer(start: channelData[bestChannel], count: frameCount)
        var mono = [Float]()
        mono.reserveCapacity(frameCount)
        for idx in 0..<frameCount {
            mono.append(convert(ptr[idx]))
        }
        return mono
    }

    public var lastCapturedSampleRateHz: Int {
        lock.withLock { _lastCapturedSampleRateHz }
    }

    public var isWarm: Bool {
        lock.withLock { isPrepared }
    }

    /// Tears down the cached warm `AVAudioEngine` graph when idle so CoreAudio buffers/RSS are released.
    /// Safe no-op while actively capturing or already evicted.
    public func evictIdle() {
        evictIdleInternal(expectedGeneration: nil)
    }

    private func evictIdleInternal(expectedGeneration: UInt64?) {
        let timerToCancel: DispatchSourceTimer? = engineLock.withLock {
            let (shouldReset, prevTimer): (Bool, DispatchSourceTimer?) = lock.withLock {
                guard !isCapturing else { return (false, nil) }
                if let expectedGeneration, idleTimer.generation != expectedGeneration {
                    return (false, nil)
                }
                let prev = idleTimer.cancel()
                let hadState = isPrepared || needsReset
                isPrepared = false
                needsReset = false
                return (hadState, prev)
            }
            if shouldReset {
                driver.reset()
            }
            return prevTimer
        }
        timerToCancel?.cancel()
    }

    private func scheduleIdleEvictionTimerLocked() -> DispatchSourceTimer? {
        guard isPrepared, !isCapturing else {
            return idleTimer.cancel()
        }
        return idleTimer.schedule(delaySeconds: idleEvictionSeconds, queue: evictionQueue) { [weak self] expectedGen in
            self?.evictIdleInternal(expectedGeneration: expectedGen)
        }
    }

    private func scheduleMidCaptureRecoveryLocked(expectedSession: UInt64) -> (DispatchSourceTimer?, UInt64?) {
        guard midCaptureRecoveryDelaySeconds > 0 else {
            return (recoveryTimer.cancel(), expectedSession)
        }
        let prev = recoveryTimer.schedule(
            delaySeconds: midCaptureRecoveryDelaySeconds,
            queue: recoveryQueue,
            maxLeewayMs: 25
        ) { [weak self] expectedGen in
            self?.recoverMidCaptureIfNeeded(expectedSession: expectedSession, expectedGeneration: expectedGen)
        }
        return (prev, nil)
    }

    private func dispatchScheduledRecovery(_ scheduled: (prevTimer: DispatchSourceTimer?, immediateSession: UInt64?)) {
        scheduled.prevTimer?.cancel()
        if let sid = scheduled.immediateSession {
            recoveryQueue.async { [weak self] in
                self?.recoverMidCaptureIfNeeded(expectedSession: sid, expectedGeneration: nil)
            }
        }
    }

    private func makeTapBufferHandler(
        activeSession: UInt64,
        onFrame: @escaping @Sendable (AudioFrame) -> Void
    ) -> @Sendable ([Float], Int) -> Void {
        { [weak self] samples, bufferRate in
            guard let self else { return }
            // Keep CoreAudio real-time thread lock/I/O-free by handing samples to the serial delivery queue.
            self.deliveryQueue.async {
                let targetRate: Int? = self.lock.withLock {
                    guard self.sessionID == activeSession else { return nil }
                    if self.sessionSampleRateHz == 0 {
                        self.sessionSampleRateHz = bufferRate >= 8_000 ? bufferRate : self._lastCapturedSampleRateHz
                    }
                    if self.midCaptureRecoveryAttempts > 0 {
                        self.healthyFramesSinceRecovery += 1
                        if self.healthyFramesSinceRecovery >= Self.healthyFramesToResetRecoveryBudget {
                            self.midCaptureRecoveryAttempts = 0
                            self.healthyFramesSinceRecovery = 0
                        }
                    }
                    return self.sessionSampleRateHz
                }
                guard let targetRate else { return }
                let effectiveRate = bufferRate >= 8_000 ? bufferRate : targetRate
                let normalizedSamples = (effectiveRate != targetRate)
                    ? Self.resampleLinear(samples, fromRateHz: effectiveRate, toRateHz: targetRate)
                    : samples
                let isCurrentSession: Bool = self.lock.withLock {
                    guard self.sessionID == activeSession else { return false }
                    self._lastCapturedSampleRateHz = targetRate
                    self.capturedSamples.append(contentsOf: normalizedSamples)
                    return true
                }
                guard isCurrentSession else { return }
                let vad = VoiceActivityDetector.analyze(samples: normalizedSamples)
                // 8-band voice-range perceptual dB spectrum animates the pill expressively without altering PCM sent to ASR.
                let visualBands8 = VoiceActivityDetector.extractVisualBands8(
                    samples: normalizedSamples,
                    sampleRateHz: targetRate
                )
                let visualBands32 = VoiceActivityDetector.expandBands8To32(visualBands8)
                onFrame(AudioFrame(
                    samples: normalizedSamples,
                    sampleRateHz: targetRate,
                    rmsBands: visualBands32,
                    speechDetected: vad.speechDetected
                ))
            }
            // Wake stopCaptureInternal early if it is waiting for an in-flight trailing tap buffer.
            let flushWaiter: DispatchSemaphore? = self.lock.withLock {
                guard self.sessionID == activeSession, let waiter = self.stopFlushWaiter else { return nil }
                self.stopFlushWaiter = nil
                return waiter
            }
            flushWaiter?.signal()
        }
    }

    /// Auto-recovers from mid-capture `.AVAudioEngineConfigurationChange` (e.g. Bluetooth A2DP->HFP route switches)
    /// while preserving `capturedSamples` and `sessionID`, bounded by `maxMidCaptureRecoveryAttempts`.
    private func recoverMidCaptureIfNeeded(expectedSession: UInt64, expectedGeneration: UInt64?) {
        let retryDispatch: (DispatchSourceTimer?, UInt64?) = engineLock.withLock {
            let snapshot: (onFrame: (@Sendable (AudioFrame) -> Void), attempt: Int)? = lock.withLock {
                guard isCapturing, sessionID == expectedSession, needsReset else {
                    return nil
                }
                if let expectedGeneration, recoveryTimer.generation != expectedGeneration {
                    return nil
                }
                guard midCaptureRecoveryAttempts < maxMidCaptureRecoveryAttempts,
                      let handler = activeFrameHandler
                else {
                    return nil
                }
                midCaptureRecoveryAttempts += 1
                healthyFramesSinceRecovery = 0
                needsReset = false
                isPrepared = false
                return (handler, midCaptureRecoveryAttempts)
            }
            guard let (onFrame, attempt) = snapshot else {
                return (nil, nil)
            }

            driver.reset()
            do {
                let sampleRate = try driver.start(
                    onBuffer: makeTapBufferHandler(activeSession: expectedSession, onFrame: onFrame)
                )
                return lock.withLock {
                    guard isCapturing, sessionID == expectedSession else { return (nil, nil) }
                    if sessionSampleRateHz == 0, sampleRate >= 8_000 {
                        sessionSampleRateHz = sampleRate
                        _lastCapturedSampleRateHz = sampleRate
                    }
                    isPrepared = true
                    if needsReset, midCaptureRecoveryAttempts < maxMidCaptureRecoveryAttempts {
                        return scheduleMidCaptureRecoveryLocked(expectedSession: expectedSession)
                    }
                    return (nil, nil)
                }
            } catch {
                driver.reset()
                let msg = "[owo-speak] WARNING: AVAudioEngine mid-capture route recovery failed (attempt \(attempt)/\(maxMidCaptureRecoveryAttempts)): \(error)\n"
                FileHandle.standardError.write(Data(msg.utf8))
                return lock.withLock {
                    isPrepared = false
                    needsReset = true
                    guard isCapturing,
                          sessionID == expectedSession,
                          midCaptureRecoveryAttempts < maxMidCaptureRecoveryAttempts
                    else {
                        return (nil, nil)
                    }
                    return scheduleMidCaptureRecoveryLocked(expectedSession: expectedSession)
                }
            }
        }
        dispatchScheduledRecovery(retryDispatch)
    }

    /// Pre-warms the underlying `AVAudioEngine` graph without starting microphone capture (safe when mic is already authorized).
    public func prewarm() {
        engineLock.lock()
        defer { engineLock.unlock() }

        let (shouldSkip, shouldReset): (Bool, Bool) = lock.withLock {
            if isCapturing { return (true, false) }
            if needsReset {
                needsReset = false
                isPrepared = false
                return (false, true)
            }
            return (isPrepared, false)
        }
        guard !shouldSkip else { return }

        if shouldReset {
            driver.reset()
        }
        do {
            let rate = try driver.prepare()
            if rate >= 8_000 {
                let prevTimer = lock.withLock { () -> DispatchSourceTimer? in
                    _lastCapturedSampleRateHz = rate
                    isPrepared = true
                    return scheduleIdleEvictionTimerLocked()
                }
                prevTimer?.cancel()
            }
        } catch {
            let msg = "[owo-speak] WARNING: AVAudioEngine prewarm failed: \(error)\n"
            FileHandle.standardError.write(Data(msg.utf8))
        }
    }

    public func startCapture(onFrame: @escaping @Sendable (AudioFrame) -> Void) throws {
        engineLock.lock()
        defer { engineLock.unlock() }

        // Detach any prior active capture and bump sessionID so queued delivery blocks from old sessions are ignored.
        let (wasCapturing, shouldReset, activeSession, prevTimer, prevRecTimer): (Bool, Bool, UInt64, DispatchSourceTimer?, DispatchSourceTimer?) = lock.withLock {
            let prevCapturing = isCapturing
            let prevReset = needsReset
            let cancelled = idleTimer.cancel()
            let cancelledRecovery = recoveryTimer.cancel()
            isCapturing = false
            needsReset = false
            activeFrameHandler = nil
            stopFlushWaiter = nil
            midCaptureRecoveryAttempts = 0
            healthyFramesSinceRecovery = 0
            sessionSampleRateHz = 0
            if prevReset { isPrepared = false }
            sessionID &+= 1
            capturedSamples.removeAll(keepingCapacity: true)
            return (prevCapturing, prevReset, sessionID, cancelled, cancelledRecovery)
        }
        prevTimer?.cancel()
        prevRecTimer?.cancel()

        if shouldReset {
            driver.reset()
        } else if wasCapturing {
            driver.stopAndKeepWarm()
        }

        let sampleRate: Int
        do {
            sampleRate = try driver.start(
                onBuffer: makeTapBufferHandler(activeSession: activeSession, onFrame: onFrame)
            )
        } catch {
            // Reset cleanly on start failure so no stale warm graph lingers without an eviction timer.
            driver.reset()
            lock.withLock {
                isPrepared = false
                isCapturing = false
                activeFrameHandler = nil
            }
            throw error
        }

        let midStartRecovery: (DispatchSourceTimer?, UInt64?) = lock.withLock {
            if sampleRate >= 8_000 {
                sessionSampleRateHz = sampleRate
                _lastCapturedSampleRateHz = sampleRate
            }
            isPrepared = true
            isCapturing = true
            activeFrameHandler = onFrame
            // Handle a route switch notification that raced during driver.start().
            if needsReset, midCaptureRecoveryAttempts < maxMidCaptureRecoveryAttempts {
                return scheduleMidCaptureRecoveryLocked(expectedSession: activeSession)
            }
            return (nil, nil)
        }
        dispatchScheduledRecovery(midStartRecovery)
    }

    public func stopCapture() -> [Float] {
        stopCaptureInternal(flushTrailingAudio: true, scheduleIdleEviction: true)
    }

    public func discardCapture() {
        _ = stopCaptureInternal(flushTrailingAudio: false, scheduleIdleEviction: true)
    }

    private func stopCaptureInternal(flushTrailingAudio: Bool, scheduleIdleEviction: Bool) -> [Float] {
        let (stoppedSession, timerToCancel): (UInt64, DispatchSourceTimer?) = engineLock.withLock {
            let flushWaiter = (flushTrailingAudio && stopFlushGraceSeconds > 0) ? DispatchSemaphore(value: 0) : nil
            let (wasCapturing, sid, recTimer): (Bool, UInt64, DispatchSourceTimer?) = lock.withLock {
                let active = isCapturing
                isCapturing = false
                activeFrameHandler = nil
                stopFlushWaiter = active ? flushWaiter : nil
                let cancelledRecovery = recoveryTimer.cancel()
                return (active, sessionID, cancelledRecovery)
            }
            recTimer?.cancel()

            var prevTimer: DispatchSourceTimer?
            if wasCapturing {
                // Wait up to stopFlushGraceSeconds for one in-flight tap buffer to land, waking immediately if it arrives.
                if let flushWaiter {
                    _ = flushWaiter.wait(timeout: .now() + stopFlushGraceSeconds)
                    lock.withLock {
                        stopFlushWaiter = nil
                    }
                }
                let shouldReset: Bool = lock.withLock {
                    let resetFlag = needsReset
                    needsReset = false
                    if resetFlag { isPrepared = false }
                    return resetFlag
                }
                if shouldReset {
                    driver.reset()
                } else {
                    driver.stopAndKeepWarm()
                    if scheduleIdleEviction {
                        prevTimer = lock.withLock { scheduleIdleEvictionTimerLocked() }
                    }
                }
            }
            return (sid, prevTimer)
        }
        timerToCancel?.cancel()

        // Release engineLock before deliveryQueue.sync so callbacks on deliveryQueue can never ABBA-deadlock with engineLock.
        let drainSamples: () -> [Float] = {
            self.lock.withLock {
                // Only harvest samples if a newer startCapture has not already started a fresh session.
                guard self.sessionID == stoppedSession else { return [] }
                self.sessionID &+= 1
                let result = self.capturedSamples
                self.capturedSamples.removeAll(keepingCapacity: false)
                return result
            }
        }
        if DispatchQueue.getSpecific(key: Self.deliveryQueueKey) != nil {
            return drainSamples()
        }
        return deliveryQueue.sync(execute: drainSamples)
    }
}

/// Injectable in-process audio source for headless `speak.inject` and deterministic tests (zero mic TCC).
public final class FixtureAudioCaptureSource: AudioCaptureSource, @unchecked Sendable {
    private let lock = NSLock()
    private var active = false
    private var handler: (@Sendable (AudioFrame) -> Void)?
    private var buffer: [Float] = []
    private var _lastCapturedSampleRateHz: Int = 16_000

    public init() {}

    public var isCapturing: Bool {
        lock.withLock { active }
    }

    public var lastCapturedSampleRateHz: Int {
        lock.withLock { _lastCapturedSampleRateHz }
    }

    public func startCapture(onFrame: @escaping @Sendable (AudioFrame) -> Void) throws {
        lock.lock()
        defer { lock.unlock() }
        active = true
        handler = onFrame
        buffer.removeAll(keepingCapacity: true)
        _lastCapturedSampleRateHz = 16_000
    }

    public func feed(frame: AudioFrame) {
        let cb: (@Sendable (AudioFrame) -> Void)? = lock.withLock {
            guard active else { return nil }
            if frame.sampleRateHz >= 8_000 {
                _lastCapturedSampleRateHz = frame.sampleRateHz
            }
            buffer.append(contentsOf: frame.samples)
            return handler
        }
        cb?(frame)
    }

    public func stopCapture() -> [Float] {
        lock.lock()
        defer { lock.unlock() }
        active = false
        handler = nil
        let out = buffer
        buffer.removeAll(keepingCapacity: false)
        return out
    }
}

/// ASR transcription output produced by CoreML/ANE or XPC worker.
public struct TranscriptionResult: Sendable, Equatable, Codable {
    public let text: String
    public let language: String
    public let computeUnits: String
    public let confidence: Double

    public init(text: String, language: String = "en", computeUnits: String = "cpuAndNeuralEngine", confidence: Double = 1.0) {
        self.text = text
        self.language = language
        self.computeUnits = computeUnits
        self.confidence = confidence
    }
}

/// Injectable ASR inference seam (`CoreML` / Apple Neural Engine or `owo-core.xpc` remote worker).
public protocol ASREngine: Sendable {
    var computeUnitsName: String { get }
    func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult
    func evictIdle()
}

public extension ASREngine {
    func evictIdle() {}
}

/// Watches macOS memory pressure notifications (`.warning` / `.critical`) to evict idle audio/ASR resources.
public final class SpeakMemoryPressureMonitor: @unchecked Sendable {
    private let lock = NSLock()
    private var source: DispatchSourceMemoryPressure?
    private let onPressure: @Sendable () -> Void

    public init(
        queue: DispatchQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.memory-pressure", qos: .utility),
        eventMask: DispatchSource.MemoryPressureEvent = [.warning, .critical],
        onPressure: @escaping @Sendable () -> Void
    ) {
        self.onPressure = onPressure
        let src = DispatchSource.makeMemoryPressureSource(eventMask: eventMask, queue: queue)
        src.setEventHandler {
            onPressure()
        }
        self.source = src
        src.resume()
    }

    /// Invokes the pressure callback synchronously when active (for deterministic tests without OS memory pressure).
    public func simulatePressureEvent() {
        let active = lock.withLock { source != nil }
        guard active else { return }
        onPressure()
    }

    public func stop() {
        let toCancel: DispatchSourceMemoryPressure? = lock.withLock {
            let current = source
            source = nil
            return current
        }
        toCancel?.cancel()
    }

    deinit {
        stop()
    }
}

/// Typed fail-closed errors returned by `CoreMLANEASREngine`.
public enum CoreMLASRError: Error, Sendable, Equatable, CustomStringConvertible {
    case invalidSampleRate(Int)
    case modelNotLoaded(searchedPaths: [String])
    case unsupportedModelInput(String)
    case unsupportedModelOutput(String)
    case predictionFailed(String)

    public var description: String {
        switch self {
        case .invalidSampleRate(let rate):
            return "Invalid audio sample rate \(rate) Hz (expected 8000..=384000)."
        case .modelNotLoaded(let searched):
            let locations = searched.isEmpty ? "$OWO_HOME/products/speak/models/" : searched.joined(separator: ", ")
            return "No compiled CoreML ASR model (.mlmodelc) loaded. Install weights under \(locations) or use --live-audio."
        case .unsupportedModelInput(let detail):
            return "Unsupported CoreML ASR model input schema: \(detail)"
        case .unsupportedModelOutput(let detail):
            return "Unsupported CoreML ASR model output schema: \(detail)"
        case .predictionFailed(let reason):
            return "CoreML ASR prediction failed: \(reason)"
        }
    }
}

/// Explicit deterministic test/fixture `ASREngine` for weightless CI/headless tests.
public final class FixtureASREngine: ASREngine, @unchecked Sendable {
    public let computeUnitsName: String
    private let transcript: String?

    public init(computeUnitsName: String = "cpuAndNeuralEngine", transcript: String? = nil) {
        self.computeUnitsName = computeUnitsName
        self.transcript = transcript
    }

    public func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        guard (8_000...384_000).contains(sampleRateHz) else {
            throw CoreMLASRError.invalidSampleRate(sampleRateHz)
        }
        guard !samples.isEmpty else {
            return TranscriptionResult(text: "", language: language, computeUnits: computeUnitsName, confidence: 1.0)
        }
        let vad = VoiceActivityDetector.analyze(samples: samples)
        if !vad.speechDetected {
            return TranscriptionResult(text: "", language: language, computeUnits: computeUnitsName, confidence: 1.0)
        }
        let resolved = transcript ?? "fixture transcript (\(samples.count) samples)"
        return TranscriptionResult(
            text: resolved,
            language: language,
            computeUnits: computeUnitsName,
            confidence: 1.0
        )
    }
}

/// CoreML / ANE (`MLComputeUnits.cpuAndNeuralEngine` / `.cpuAndGPU`) transcription engine.
///
/// Runs real `MLModel.prediction(from:)` when a compiled `.mlmodelc` is installed and fails closed with
/// `CoreMLASRError.modelNotLoaded` when weights are absent (never emitting synthetic stub transcripts).
public final class CoreMLANEASREngine: ASREngine, @unchecked Sendable {
    public enum ComputeMode: String, Sendable, Equatable {
        case cpuAndNeuralEngine
        case cpuAndGPU

        public var mlComputeUnits: MLComputeUnits {
            switch self {
            case .cpuAndNeuralEngine: return .cpuAndNeuralEngine
            case .cpuAndGPU: return .cpuAndGPU
            }
        }
    }

    public static let defaultIdleUnloadSeconds: TimeInterval = 60.0

    private let lock = NSLock()
    private let evictionQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.asr-idle-evict", qos: .utility)
    private let idleUnloadSeconds: TimeInterval
    private var _computeMode: ComputeMode
    public let modelURL: URL?
    public let searchedModelPaths: [String]
    private var compiledModel: MLModel?
    private var idleTimer = IdleTimerSlot()
    private var modelGeneration: UInt64 = 0
    private var activeTranscriptions: Int = 0
    private var pendingUnload: Bool = false

    public var computeMode: ComputeMode {
        lock.withLock { _computeMode }
    }

    public var computeUnitsName: String {
        computeMode.rawValue
    }

    public var isModelLoaded: Bool {
        lock.withLock { compiledModel != nil }
    }

    public var activeMLComputeUnits: MLComputeUnits? {
        lock.withLock { compiledModel?.configuration.computeUnits }
    }

    public init(
        computeMode: ComputeMode = .cpuAndNeuralEngine,
        modelURL: URL? = nil,
        searchedModelPaths: [String] = [],
        loadEagerly: Bool = true,
        idleUnloadSeconds: TimeInterval = defaultIdleUnloadSeconds
    ) throws {
        self._computeMode = computeMode
        self.modelURL = modelURL
        self.searchedModelPaths = searchedModelPaths
        self.idleUnloadSeconds = idleUnloadSeconds.isFinite ? max(0.0, idleUnloadSeconds) : 0.0
        if loadEagerly, let modelURL {
            self.compiledModel = try Self.loadCompiledModel(at: modelURL, computeMode: computeMode)
            let prev = lock.withLock { scheduleIdleUnloadTimerLocked() }
            prev?.cancel()
        } else {
            self.compiledModel = nil
        }
    }

    deinit {
        let timer = lock.withLock { idleTimer.cancel() }
        timer?.cancel()
    }

    /// Releases the loaded `.mlmodelc` weights when idle so RSS/ANE memory is reclaimed; next `transcribe()` reloads lazily.
    /// If a transcription is currently active, defers eviction until it finishes so one-shot memory pressure events are not lost.
    public func unloadModel() {
        unloadModelInternal(expectedGeneration: nil)
    }

    public func evictIdle() {
        unloadModel()
    }

    private func unloadModelInternal(expectedGeneration: UInt64?) {
        let timerToCancel: DispatchSourceTimer? = lock.withLock {
            if let expectedGeneration {
                guard activeTranscriptions == 0, idleTimer.generation == expectedGeneration else { return nil }
            } else if activeTranscriptions > 0 {
                pendingUnload = true
                return idleTimer.cancel()
            }
            pendingUnload = false
            modelGeneration &+= 1
            compiledModel = nil
            return idleTimer.cancel()
        }
        timerToCancel?.cancel()
    }

    private func scheduleIdleUnloadTimerLocked() -> DispatchSourceTimer? {
        guard compiledModel != nil, activeTranscriptions == 0 else {
            return idleTimer.cancel()
        }
        return idleTimer.schedule(delaySeconds: idleUnloadSeconds, queue: evictionQueue) { [weak self] expectedGen in
            self?.unloadModelInternal(expectedGeneration: expectedGen)
        }
    }

    /// Updates `MLComputeUnits` (e.g. on `owod` `config.changed`) and reloads the `.mlmodelc` only if currently loaded.
    public func updateComputeMode(_ mode: ComputeMode) throws {
        let (shouldReload, expectedModelGen): (Bool, UInt64) = lock.withLock {
            if _computeMode == mode { return (false, modelGeneration) }
            _computeMode = mode
            modelGeneration &+= 1
            return (modelURL != nil && compiledModel != nil, modelGeneration)
        }
        guard shouldReload, let modelURL else { return }
        let reloaded = try Self.loadCompiledModel(at: modelURL, computeMode: mode)
        let prevTimer = lock.withLock { () -> DispatchSourceTimer? in
            // Only swap if another concurrent update or unload did not supersede this reload.
            if _computeMode == mode && modelGeneration == expectedModelGen {
                compiledModel = reloaded
                return scheduleIdleUnloadTimerLocked()
            }
            return nil
        }
        prevTimer?.cancel()
    }

    /// Resolves an installed `.mlmodelc` from `OWO_SPEAK_MODEL_PATH`, app bundle resources, or `$OWO_HOME/products/speak/models/`.
    public static func resolveInstalledModelURL(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        bundleResourceURL: URL? = Bundle.main.resourceURL
    ) -> (url: URL?, searchedPaths: [String]) {
        var searched: [String] = []
        let preferredNames = ["speak-asr.mlmodelc", "whisper.mlmodelc"]

        if let explicit = environment["OWO_SPEAK_MODEL_PATH"], !explicit.isEmpty {
            searched.append(explicit)
            let url = URL(fileURLWithPath: explicit, isDirectory: true)
            if isVerifiedModelDirectory(url) {
                return (url, searched)
            }
        }

        if let bundleResourceURL {
            searched.append(bundleResourceURL.path)
            if let found = findModel(in: bundleResourceURL, preferredNames: preferredNames) {
                return (found, searched)
            }
        }

        let modelsDir = SafePathPolicy.resolveOWOHome(environment: environment)
            .appendingPathComponent("products", isDirectory: true)
            .appendingPathComponent("speak", isDirectory: true)
            .appendingPathComponent("models", isDirectory: true)
        searched.append(modelsDir.path)
        if let found = findModel(in: modelsDir, preferredNames: preferredNames) {
            return (found, searched)
        }

        return (nil, searched)
    }

    public func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        guard (8_000...384_000).contains(sampleRateHz) else {
            throw CoreMLASRError.invalidSampleRate(sampleRateHz)
        }
        let initialMode = lock.withLock { _computeMode }
        guard !samples.isEmpty else {
            return TranscriptionResult(text: "", language: language, computeUnits: initialMode.rawValue, confidence: 1.0)
        }
        let vad = VoiceActivityDetector.analyze(samples: samples)
        if !vad.speechDetected {
            return TranscriptionResult(text: "", language: language, computeUnits: initialMode.rawValue, confidence: 1.0)
        }

        let (mode, cachedModel, expectedModelGen, timerToCancel): (ComputeMode, MLModel?, UInt64, DispatchSourceTimer?) = lock.withLock {
            activeTranscriptions += 1
            let prev = idleTimer.cancel()
            return (_computeMode, compiledModel, modelGeneration, prev)
        }
        timerToCancel?.cancel()
        defer {
            let prevTimer: DispatchSourceTimer? = lock.withLock {
                activeTranscriptions = max(0, activeTranscriptions - 1)
                guard activeTranscriptions == 0 else { return nil }
                if pendingUnload {
                    pendingUnload = false
                    modelGeneration &+= 1
                    compiledModel = nil
                    return idleTimer.cancel()
                }
                if compiledModel != nil {
                    return scheduleIdleUnloadTimerLocked()
                }
                return nil
            }
            prevTimer?.cancel()
        }

        let model: MLModel
        if let cachedModel {
            model = cachedModel
        } else {
            guard let modelURL else {
                throw CoreMLASRError.modelNotLoaded(searchedPaths: searchedModelPaths)
            }
            let loaded = try Self.loadCompiledModel(at: modelURL, computeMode: mode)
            lock.withLock {
                if _computeMode == mode && modelGeneration == expectedModelGen && compiledModel == nil {
                    compiledModel = loaded
                }
            }
            model = loaded
        }

        let chunks: [[Float]]
        if let fixedWindow = Self.fixedMultiArrayWindowSize(for: model.modelDescription),
           fixedWindow >= max(800, sampleRateHz / 10),
           samples.count > fixedWindow {
            chunks = Self.chunkSamplesForFixedWindow(
                samples: samples,
                sampleRateHz: sampleRateHz,
                windowSize: fixedWindow
            )
        } else {
            chunks = [samples]
        }

        var transcripts: [String] = []
        var confidences: [Double] = []
        for chunk in chunks where !chunk.isEmpty {
            if chunks.count > 1, chunk.count >= 160, !VoiceActivityDetector.analyze(samples: chunk).speechDetected {
                continue
            }
            let inputProvider = try Self.makeInputFeatureProvider(
                for: model.modelDescription,
                samples: chunk,
                sampleRateHz: sampleRateHz,
                language: language
            )
            let output: any MLFeatureProvider
            do {
                output = try model.prediction(from: inputProvider)
            } catch {
                throw CoreMLASRError.predictionFailed(error.localizedDescription)
            }

            let (text, confidence) = try Self.extractTranscript(from: output, description: model.modelDescription)
            if !text.isEmpty {
                transcripts.append(text)
                confidences.append(confidence)
            }
        }

        let joinedText = AppleOnDeviceASREngine.joinTranscripts(transcripts)
        let avgConfidence = confidences.isEmpty
            ? 1.0
            : confidences.reduce(0.0, +) / Double(confidences.count)
        return TranscriptionResult(
            text: joinedText,
            language: language,
            computeUnits: mode.rawValue,
            confidence: avgConfidence
        )
    }

    /// Splits `samples` into chunks that never exceed `windowSize` samples, preferring silence valleys when `windowSize >= 2s`.
    public static func chunkSamplesForFixedWindow(
        samples: [Float],
        sampleRateHz: Int,
        windowSize: Int
    ) -> [[Float]] {
        guard !samples.isEmpty else { return [] }
        let safeWindow = max(1, windowSize)
        if samples.count <= safeWindow {
            return [samples]
        }

        let maxChunkSec = sampleRateHz > 0 ? Double(safeWindow) / Double(sampleRateHz) : 0.0
        let rawChunks: [[Float]]
        if maxChunkSec >= 2.0 {
            rawChunks = AudioChunker.splitAtSilenceValleys(
                samples: samples,
                sampleRateHz: Double(sampleRateHz),
                targetChunkSec: maxChunkSec * 0.8,
                maxChunkSec: maxChunkSec,
                searchWindowSec: min(5.0, maxChunkSec * 0.2),
                valleyFrameSec: min(0.15, maxChunkSec * 0.05)
            )
        } else {
            rawChunks = [samples]
        }

        var bounded: [[Float]] = []
        for chunk in rawChunks where !chunk.isEmpty {
            if chunk.count <= safeWindow {
                bounded.append(chunk)
            } else {
                var idx = 0
                while idx < chunk.count {
                    let end = min(chunk.count, idx + safeWindow)
                    bounded.append(Array(chunk[idx..<end]))
                    idx = end
                }
            }
        }
        return bounded
    }

    private static func fixedMultiArrayWindowSize(for description: MLModelDescription) -> Int? {
        var minWindow: Int?
        for (_, desc) in description.inputDescriptionsByName where desc.type == .multiArray {
            guard let rawShape = desc.multiArrayConstraint?.shape, !rawShape.isEmpty else {
                continue
            }
            guard rawShape.allSatisfy({ $0.intValue > 0 }) else {
                continue
            }
            var capacity = 1
            var overflowed = false
            for dim in rawShape {
                let (next, overflow) = capacity.multipliedReportingOverflow(by: dim.intValue)
                if overflow {
                    overflowed = true
                    break
                }
                capacity = next
            }
            guard !overflowed, capacity > 0 else { continue }
            if let existing = minWindow {
                minWindow = min(existing, capacity)
            } else {
                minWindow = capacity
            }
        }
        return minWindow
    }

    private static func loadCompiledModel(at url: URL, computeMode: ComputeMode) throws -> MLModel {
        try validateSafeFilePath(url.path)
        try SafePathPolicy.refuseSymlinksOnAncestors(url.path)
        let config = MLModelConfiguration()
        config.computeUnits = computeMode.mlComputeUnits
        return try MLModel(contentsOf: url, configuration: config)
    }

    private static func findModel(in directory: URL, preferredNames: [String]) -> URL? {
        guard (try? SafePathPolicy.refuseSymlinksOnAncestors(directory.path)) != nil else {
            return nil
        }
        for name in preferredNames {
            let candidate = directory.appendingPathComponent(name, isDirectory: true)
            if isVerifiedModelDirectory(candidate) {
                return candidate
            }
        }
        guard let entries = try? FileManager.default.contentsOfDirectory(atPath: directory.path).sorted() else {
            return nil
        }
        for entry in entries where entry.hasSuffix(".mlmodelc") {
            let candidate = directory.appendingPathComponent(entry, isDirectory: true)
            if isVerifiedModelDirectory(candidate) {
                return candidate
            }
        }
        return nil
    }

    private static func isVerifiedModelDirectory(_ url: URL) -> Bool {
        guard url.pathExtension == "mlmodelc" else { return false }
        guard (try? validateSafeFilePath(url.path)) != nil else { return false }
        guard (try? SafePathPolicy.refuseSymlinksOnAncestors(url.path)) != nil else { return false }
        var st = Darwin.stat()
        guard Darwin.lstat(url.path, &st) == 0 else { return false }
        return (st.st_mode & S_IFMT) == S_IFDIR
    }

    private static func makeInputFeatureProvider(
        for description: MLModelDescription,
        samples: [Float],
        sampleRateHz: Int,
        language: String
    ) throws -> MLDictionaryFeatureProvider {
        var features: [String: MLFeatureValue] = [:]
        let inputs = description.inputDescriptionsByName
        guard !inputs.isEmpty else {
            throw CoreMLASRError.unsupportedModelInput("model declares zero input features")
        }

        for (name, desc) in inputs {
            let lower = name.lowercased()
            switch desc.type {
            case .multiArray:
                let array = try makeAudioMultiArray(constraint: desc.multiArrayConstraint, samples: samples)
                features[name] = MLFeatureValue(multiArray: array)
            case .string:
                features[name] = MLFeatureValue(string: language)
            case .int64:
                let value: Int64 = lower.contains("rate") ? Int64(sampleRateHz) : Int64(samples.count)
                features[name] = MLFeatureValue(int64: value)
            case .double:
                let value: Double = lower.contains("rate") ? Double(sampleRateHz) : Double(samples.count)
                features[name] = MLFeatureValue(double: value)
            default:
                if !desc.isOptional {
                    throw CoreMLASRError.unsupportedModelInput("unsupported required input '\(name)' of type \(desc.type.rawValue)")
                }
            }
        }
        do {
            return try MLDictionaryFeatureProvider(dictionary: features)
        } catch {
            throw CoreMLASRError.unsupportedModelInput(error.localizedDescription)
        }
    }

    private static func makeAudioMultiArray(
        constraint: MLMultiArrayConstraint?,
        samples: [Float]
    ) throws -> MLMultiArray {
        let dataType: MLMultiArrayDataType
        switch constraint?.dataType {
        case .double: dataType = .double
        case .int32: dataType = .int32
        default: dataType = .float32
        }

        let shape: [NSNumber]
        if let rawShape = constraint?.shape, !rawShape.isEmpty {
            shape = rawShape.map { dim in
                dim.intValue > 0 ? dim : NSNumber(value: max(1, samples.count))
            }
        } else {
            shape = [NSNumber(value: max(1, samples.count))]
        }

        let array: MLMultiArray
        do {
            array = try MLMultiArray(shape: shape, dataType: dataType)
        } catch {
            throw CoreMLASRError.unsupportedModelInput("failed to allocate MLMultiArray \(shape): \(error.localizedDescription)")
        }

        let total = array.count
        let copyCount = min(total, samples.count)
        for idx in 0..<total {
            let sample: Float = idx < copyCount
                ? (samples[idx].isFinite ? min(max(samples[idx], -1.0), 1.0) : 0.0)
                : 0.0
            switch dataType {
            case .double:
                array[idx] = NSNumber(value: Double(sample))
            case .int32:
                array[idx] = NSNumber(value: Int32(clamping: Int((sample * 32_767.0).rounded())))
            default:
                array[idx] = NSNumber(value: sample)
            }
        }
        return array
    }

    private static func extractTranscript(
        from output: any MLFeatureProvider,
        description: MLModelDescription
    ) throws -> (text: String, confidence: Double) {
        let confidence: Double = {
            if let conf = output.featureValue(for: "confidence") {
                if conf.type == .double, conf.doubleValue.isFinite {
                    return min(max(conf.doubleValue, 0.0), 1.0)
                }
            }
            return 1.0
        }()

        var candidates: [String] = []
        if let predicted = description.predictedFeatureName {
            candidates.append(predicted)
        }
        candidates.append(contentsOf: ["text", "transcript", "transcription", "output", "tokens"])
        candidates.append(contentsOf: output.featureNames.sorted())

        var seen = Set<String>()
        for key in candidates where seen.insert(key).inserted {
            guard let feature = output.featureValue(for: key) else { continue }
            switch feature.type {
            case .string:
                let text = feature.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
                return (text, confidence)
            case .multiArray:
                guard let arr = feature.multiArrayValue else { continue }
                var scalars: [UnicodeScalar] = []
                scalars.reserveCapacity(arr.count)
                for idx in 0..<arr.count {
                    let code = arr[idx].intValue
                    if code == 0 { break }
                    if let scalar = UnicodeScalar(code), code >= 0x20 {
                        scalars.append(scalar)
                    }
                }
                let decoded = String(String.UnicodeScalarView(scalars)).trimmingCharacters(in: .whitespacesAndNewlines)
                return (decoded, confidence)
            default:
                continue
            }
        }

        throw CoreMLASRError.unsupportedModelOutput("no decodable string or token-array output in \(output.featureNames.sorted())")
    }
}

/// Typed fail-closed errors returned by `AppleOnDeviceASREngine`.
public enum AppleASRError: Error, Sendable, Equatable, CustomStringConvertible {
    case invalidSampleRate(Int)
    case notAuthorized(String)
    case onDeviceUnavailable(String)
    case audioBufferCreationFailed
    case recognitionFailed(String)
    case timeout(TimeInterval)

    public var description: String {
        switch self {
        case .invalidSampleRate(let rate):
            return "Invalid audio sample rate \(rate) Hz (expected 8000..=384000)."
        case .notAuthorized(let status):
            return "Speech Recognition permission not granted (\(status)). Enable Speech Recognition in System Settings -> Privacy & Security -> Speech Recognition."
        case .onDeviceUnavailable(let localeID):
            return "On-device speech recognition is unavailable for locale '\(localeID)'. Enable Dictation in System Settings -> Keyboard -> Dictation."
        case .audioBufferCreationFailed:
            return "Failed to allocate AVAudioPCMBuffer for on-device speech recognition."
        case .recognitionFailed(let reason):
            return "On-device speech recognition failed: \(reason)"
        case .timeout(let seconds):
            return "On-device speech recognition timed out after \(String(format: "%.1f", seconds))s."
        }
    }
}

/// Pure silence-aware audio chunker that splits long recordings at lowest-RMS valleys
/// without dropping a single sample.
public enum AudioChunker {
    public static func splitAtSilenceValleys(
        samples: [Float],
        sampleRateHz: Double,
        targetChunkSec: Double = 22.0,
        maxChunkSec: Double = 28.0,
        searchWindowSec: Double = 5.0,
        valleyFrameSec: Double = 0.15
    ) -> [[Float]] {
        guard !samples.isEmpty else { return [] }
        guard sampleRateHz.isFinite, sampleRateHz > 0 else { return [samples] }

        let safeMaxSec = (maxChunkSec.isFinite && maxChunkSec > 0) ? maxChunkSec : 28.0
        let safeTargetSec = (targetChunkSec.isFinite && targetChunkSec > 0)
            ? min(targetChunkSec, safeMaxSec)
            : min(22.0, safeMaxSec)
        let safeSearchSec = (searchWindowSec.isFinite && searchWindowSec >= 0) ? searchWindowSec : 5.0
        let safeValleySec = (valleyFrameSec.isFinite && valleyFrameSec > 0) ? valleyFrameSec : 0.15

        let maxSamples = max(1, Int((safeMaxSec * sampleRateHz).rounded()))
        let targetSamples = max(1, min(maxSamples, Int((safeTargetSec * sampleRateHz).rounded())))
        let searchSamples = max(0, Int((safeSearchSec * sampleRateHz).rounded()))
        let valleySamples = max(1, Int((safeValleySec * sampleRateHz).rounded()))
        let tinyRemainderSamples = min(maxSamples / 2, max(1, Int((1.0 * sampleRateHz).rounded())))

        if samples.count <= maxSamples {
            return [samples]
        }

        var chunks: [[Float]] = []
        var offset = 0

        while samples.count - offset > maxSamples {
            let searchStart = min(samples.count, offset + max(1, targetSamples - searchSamples))
            let searchEnd = min(samples.count, offset + maxSamples)
            let targetIdx = min(searchEnd, offset + targetSamples)

            let splitIdx: Int
            if searchStart >= searchEnd {
                splitIdx = max(offset + 1, searchEnd)
            } else {
                splitIdx = findLowestRMSValleySplit(
                    samples: samples,
                    searchStart: searchStart,
                    searchEnd: searchEnd,
                    targetIdx: targetIdx,
                    valleySamples: valleySamples
                )
            }

            let clampedSplit = min(samples.count, max(offset + 1, splitIdx))
            chunks.append(Array(samples[offset..<clampedSplit]))
            offset = clampedSplit
        }

        if offset < samples.count {
            let remainder = samples[offset..<samples.count]
            if !chunks.isEmpty && remainder.count < tinyRemainderSamples {
                chunks[chunks.count - 1].append(contentsOf: remainder)
            } else {
                chunks.append(Array(remainder))
            }
        }

        return chunks
    }

    static func findLowestRMSValleySplit(
        samples: [Float],
        searchStart: Int,
        searchEnd: Int,
        targetIdx: Int,
        valleySamples: Int
    ) -> Int {
        let span = searchEnd - searchStart
        let frameLen = min(valleySamples, max(1, span))
        let maxFrameStart = searchEnd - frameLen
        let hop = max(1, frameLen / 4)

        var bestSplit = min(searchEnd, max(searchStart, targetIdx))
        var bestRMS = Double.greatestFiniteMagnitude
        var bestDistToTarget = Int.max

        func evaluate(frameStart: Int) {
            let frameEnd = frameStart + frameLen
            var sumSq = 0.0
            for idx in frameStart..<frameEnd {
                let raw = samples[idx]
                let s = raw.isFinite ? Double(raw) : 0.0
                sumSq += s * s
            }
            let rms = sqrt(sumSq / Double(frameLen))
            let center = frameStart + frameLen / 2
            let dist = abs(center - targetIdx)
            if rms + 1e-7 < bestRMS || (abs(rms - bestRMS) <= 1e-7 && dist < bestDistToTarget) {
                bestRMS = rms
                bestSplit = center
                bestDistToTarget = dist
            }
        }

        var frameStart = searchStart
        while frameStart <= maxFrameStart {
            evaluate(frameStart: frameStart)
            frameStart += hop
        }
        if frameStart - hop < maxFrameStart {
            evaluate(frameStart: maxFrameStart)
        }

        return bestSplit
    }
}

/// Pure utterance-reset-safe transcript accumulator for Apple `Speech.framework` recognition callbacks.
///
/// Commits prior utterances when `SFSpeechRecognizer` resets `bestTranscription.formattedString` after a pause
/// or endpointing event, while replacing live refinements of the current utterance without duplication.
public struct AppleTranscriptAccumulator: Sendable, Equatable {
    private var committedUtterances: [String] = []
    private var currentUtterance: String = ""
    private var currentFirstTimestamp: TimeInterval?
    private var lastMaxSegmentEndTime: TimeInterval?
    private var currentHasMetadata: Bool = false
    private var pendingEmptyReset: Bool = false

    public init() {}

    public mutating func observe(
        text: String,
        firstSegmentTimestamp: TimeInterval?,
        maxSegmentEndTime: TimeInterval?,
        hasMetadata: Bool
    ) {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty {
            if !currentUtterance.isEmpty {
                pendingEmptyReset = true
            }
            return
        }

        let timings = Self.normalizeObservedTimings(
            firstSegmentTimestamp: firstSegmentTimestamp,
            maxSegmentEndTime: maxSegmentEndTime
        )

        if currentUtterance.isEmpty {
            currentUtterance = trimmed
            currentFirstTimestamp = timings.firstSegmentTimestamp
            lastMaxSegmentEndTime = timings.maxSegmentEndTime
            currentHasMetadata = hasMetadata
            return
        }

        let prevWords = Self.normalizedWords(currentUtterance)
        let newWords = Self.normalizedWords(trimmed)

        let shouldReset = Self.isUtteranceReset(
            prevWords: prevWords,
            newWords: newWords,
            prevFirstTimestamp: currentFirstTimestamp,
            lastMaxSegmentEndTime: lastMaxSegmentEndTime,
            prevHasMetadata: currentHasMetadata,
            newFirstTimestamp: timings.firstSegmentTimestamp,
            newHasMetadata: hasMetadata,
            afterEmptyPartial: pendingEmptyReset
        )
        pendingEmptyReset = false

        if shouldReset {
            Self.appendDeduplicated(currentUtterance, to: &committedUtterances)
            currentUtterance = trimmed
            currentFirstTimestamp = timings.firstSegmentTimestamp
            lastMaxSegmentEndTime = timings.maxSegmentEndTime
            currentHasMetadata = hasMetadata
        } else {
            currentUtterance = trimmed
            if currentFirstTimestamp == nil {
                currentFirstTimestamp = timings.firstSegmentTimestamp
            }
            if let maxEndTime = timings.maxSegmentEndTime {
                if let existing = lastMaxSegmentEndTime {
                    lastMaxSegmentEndTime = max(existing, maxEndTime)
                } else {
                    lastMaxSegmentEndTime = maxEndTime
                }
            }
            if hasMetadata {
                currentHasMetadata = true
            }
        }
    }

    public func combinedTranscript() -> String {
        var parts = committedUtterances
        if !currentUtterance.isEmpty {
            Self.appendDeduplicated(currentUtterance, to: &parts)
        }
        return AppleOnDeviceASREngine.joinTranscripts(parts)
    }

    /// Joins ordered chunk or utterance transcripts while trimming `>= 3`-word (`>= 2` distinct)
    /// suffix-to-prefix boundary overlaps without dropping repeated phrases from earlier in a chunk.
    public static func joinDeduplicatedTranscripts(_ chunks: [String]) -> String {
        var parts: [String] = []
        for chunk in chunks {
            appendDeduplicated(chunk, to: &parts, dropInteriorSubsequence: false)
        }
        return AppleOnDeviceASREngine.joinTranscripts(parts)
    }

    // Require >= 3 words and >= 2 distinct words so short/monotone repeats (e.g. "Hello there.", "Test test test.") stay intact.
    private static let minOverlapWords: Int = 3
    private static let minDistinctOverlapWords: Int = 2

    private static func appendDeduplicated(
        _ utterance: String,
        to parts: inout [String],
        dropInteriorSubsequence: Bool = true
    ) {
        let trimmed = utterance.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        guard !parts.isEmpty else {
            parts.append(trimmed)
            return
        }

        let newTokens = tokenizedWords(trimmed)
        let newWords = newTokens.compactMap(\.normalized)
        guard newWords.count >= minOverlapWords else {
            parts.append(trimmed)
            return
        }

        let committedWords = parts.flatMap { normalizedWords($0) }
        let overlapCount = suffixPrefixOverlapCount(previous: committedWords, next: newWords)
        if overlapCount >= minOverlapWords,
           Set(newWords.prefix(overlapCount)).count >= minDistinctOverlapWords {
            let remainder = dropLeadingNormalizedWords(overlapCount, from: newTokens)
            if !remainder.isEmpty {
                parts.append(remainder)
            }
            return
        }

        if dropInteriorSubsequence,
           let lastCommitted = parts.last,
           Set(newWords).count >= minDistinctOverlapWords,
           containsContiguousSubsequence(newWords, in: normalizedWords(lastCommitted)) {
            return
        }

        parts.append(trimmed)
    }

    private static func normalizeObservedTimings(
        firstSegmentTimestamp: TimeInterval?,
        maxSegmentEndTime: TimeInterval?
    ) -> (firstSegmentTimestamp: TimeInterval?, maxSegmentEndTime: TimeInterval?) {
        let validFirst = firstSegmentTimestamp.flatMap { $0.isFinite && $0 >= 0 ? $0 : nil }
        let validMaxEnd = maxSegmentEndTime.flatMap { $0.isFinite && $0 >= 0 ? $0 : nil }
        // Placeholder zeros without a positive end time indicate unpopulated Apple partial timings.
        if (validMaxEnd ?? 0) <= 0, (validFirst ?? 0) <= 0 {
            return (nil, nil)
        }
        if let first = validFirst, let maxEnd = validMaxEnd, first > maxEnd {
            return (nil, nil)
        }
        return (validFirst, validMaxEnd)
    }

    // Absorbs single-slice (~0.25s) timestamp jitter on identical-word replays without merging real pauses.
    private static let sameWordsTimestampJitterTolerance: TimeInterval = 0.25

    private static func isUtteranceReset(
        prevWords: [String],
        newWords: [String],
        prevFirstTimestamp: TimeInterval?,
        lastMaxSegmentEndTime: TimeInterval?,
        prevHasMetadata: Bool,
        newFirstTimestamp: TimeInterval?,
        newHasMetadata: Bool,
        afterEmptyPartial: Bool
    ) -> Bool {
        let sharedPrefix = sharedPrefixWordCount(prevWords, newWords)
        let overlapRatio = orderedWordOverlapRatio(prev: prevWords, new: newWords)
        let isFullPrefixExtension = !prevWords.isEmpty
            && sharedPrefix == prevWords.count
            && newWords.count >= prevWords.count
        let isPrefixOrOverlapRefinement = prevWords == newWords
            || isFullPrefixExtension
            || (sharedPrefix >= 1 && overlapRatio >= 0.5)
            || (prevWords.count >= 2 && newWords.count >= prevWords.count - 1 && overlapRatio >= 0.5)

        if let newFirst = newFirstTimestamp, let prevEnd = lastMaxSegmentEndTime,
           prevEnd > 0,
           newFirst > prevEnd - 0.1 {
            let startAdvanced = prevFirstTimestamp.map { newFirst > $0 + 0.1 } ?? true
            let extendedPrevious = isFullPrefixExtension && newWords.count > prevWords.count
            let overlappingSameWords = prevWords == newWords
                && newFirst <= prevEnd + sameWordsTimestampJitterTolerance
            if startAdvanced && !extendedPrevious && !overlappingSameWords {
                return true
            }
        }

        if afterEmptyPartial {
            let sameOrExtended = prevWords == newWords || isFullPrefixExtension
            let highOverlapRefinement = prevWords.count >= 2 && newWords.count >= prevWords.count - 1 && overlapRatio >= 0.65
            return !(sameOrExtended || highOverlapRefinement)
        }

        if (prevHasMetadata || newHasMetadata) && !isPrefixOrOverlapRefinement {
            return true
        }

        if prevWords.count >= 3 {
            let lostLeadingPrefix = sharedPrefix == 0 && overlapRatio < 0.5
            let substantiallyShorter = newWords.count < prevWords.count
                && (newWords.count * 2 <= prevWords.count || (prevWords.count - newWords.count >= 3))
            let shortenedAndDiverged = substantiallyShorter
                && (sharedPrefix < min(2, newWords.count) || overlapRatio < 0.5)
            if lostLeadingPrefix || shortenedAndDiverged {
                return true
            }
        }

        return false
    }

    private static func tokenizedWords(_ text: String) -> [(raw: Substring, normalized: String?)] {
        text.split(whereSeparator: { $0.isWhitespace }).map { token in
            let normalized = token.lowercased().trimmingCharacters(in: .punctuationCharacters)
            return (raw: token, normalized: normalized.isEmpty ? nil : normalized)
        }
    }

    private static func normalizedWords(_ text: String) -> [String] {
        tokenizedWords(text).compactMap(\.normalized)
    }

    private static func dropLeadingNormalizedWords(
        _ count: Int,
        from tokens: [(raw: Substring, normalized: String?)]
    ) -> String {
        let wordIndices = tokens.indices.filter { tokens[$0].normalized != nil }
        guard count < wordIndices.count else { return "" }
        let startIndex = count > 0 ? wordIndices[count] : tokens.startIndex
        return tokens[startIndex...].map(\.raw).joined(separator: " ")
    }

    private static func suffixPrefixOverlapCount(previous: [String], next: [String]) -> Int {
        let maxCandidate = min(previous.count, next.count)
        guard maxCandidate >= minOverlapWords else { return 0 }
        for length in stride(from: maxCandidate, through: minOverlapWords, by: -1) {
            if previous.suffix(length).elementsEqual(next.prefix(length)) {
                return length
            }
        }
        return 0
    }

    private static func containsContiguousSubsequence(_ needle: [String], in haystack: [String]) -> Bool {
        guard !needle.isEmpty, needle.count <= haystack.count else { return false }
        return (0...(haystack.count - needle.count)).contains { start in
            haystack[start..<(start + needle.count)].elementsEqual(needle)
        }
    }

    private static func sharedPrefixWordCount(_ lhs: [String], _ rhs: [String]) -> Int {
        let limit = min(lhs.count, rhs.count)
        var count = 0
        while count < limit && lhs[count] == rhs[count] {
            count += 1
        }
        return count
    }

    private static func orderedWordOverlapRatio(prev: [String], new: [String]) -> Double {
        guard !prev.isEmpty, !new.isEmpty else { return 0.0 }
        var matched = 0
        var newIdx = 0
        for word in prev {
            var scan = newIdx
            while scan < new.count {
                if new[scan] == word {
                    matched += 1
                    newIdx = scan + 1
                    break
                }
                scan += 1
            }
            if newIdx >= new.count { break }
        }
        return Double(matched) / Double(prev.count)
    }
}

/// Real 100% local on-device Apple `Speech.framework` recognizer (`requiresOnDeviceRecognition = true`).
///
/// Never calls `SFSpeechRecognizer.requestAuthorization` so `swift test` and `--headless` never trigger OS TCC.
public final class AppleOnDeviceASREngine: ASREngine, @unchecked Sendable {
    /// Default lower bound for dynamic per-chunk recognition timeout.
    public static let defaultMinimumChunkTimeoutSeconds: TimeInterval = 12.0
    /// Default upper bound for dynamic per-chunk recognition timeout (kept strictly below `SpeakUIActions`'s 30 s RPC timeout).
    public static let defaultMaximumChunkTimeoutSeconds: TimeInterval = 24.0
    /// Default stability window after `endAudio()` before completing with the latest non-empty partial when `isFinal` stalls.
    public static let defaultPostEndAudioQuiescenceSeconds: TimeInterval = 0.65
    /// Pure-silence / room-floor RMS gate (~-50.5 dBFS) kept well below quiet conversational speech (0.012 RMS).
    public static let defaultPreASRSilenceRMSThreshold: Float = 0.003
    private static let maxCachedRecognizers: Int = 8

    public let computeUnitsName: String = "appleOnDeviceANE"
    public let timeoutSeconds: TimeInterval
    /// Stability window after `endAudio()` used to finish stalled `isFinal` chunks cleanly (`0` disables quiescence cutoff).
    public let postEndAudioQuiescenceSeconds: TimeInterval

    private let cacheLock = NSLock()
    private var cachedRecognizers: [String: SFSpeechRecognizer] = [:]
    private let callbackQueue: OperationQueue
    internal let glossaryCache = CachedGlossaryLoader()

    public init(
        timeoutSeconds: TimeInterval = AppleOnDeviceASREngine.defaultMinimumChunkTimeoutSeconds,
        postEndAudioQuiescenceSeconds: TimeInterval = AppleOnDeviceASREngine.defaultPostEndAudioQuiescenceSeconds
    ) {
        let safeTimeout = timeoutSeconds.isFinite ? max(1.0, timeoutSeconds) : Self.defaultMinimumChunkTimeoutSeconds
        let safeQuiescence = (postEndAudioQuiescenceSeconds.isFinite && postEndAudioQuiescenceSeconds >= 0)
            ? min(postEndAudioQuiescenceSeconds, 10.0)
            : Self.defaultPostEndAudioQuiescenceSeconds
        self.timeoutSeconds = safeTimeout
        self.postEndAudioQuiescenceSeconds = safeQuiescence
        // Use a dedicated background OperationQueue so Speech callbacks never deadlock OperationQueue.main.
        let queue = OperationQueue()
        queue.name = "dev.owo-workshop.owo-speak.speech-asr"
        queue.maxConcurrentOperationCount = 1
        self.callbackQueue = queue
    }

    public func evictIdle() {
        cacheLock.withLock {
            cachedRecognizers.removeAll(keepingCapacity: false)
        }
        glossaryCache.invalidate()
    }

    /// Returns `true` if any 50 ms window exceeds the pure-silence room floor (`defaultPreASRSilenceRMSThreshold`).
    internal static func containsSpeechForASR(samples: [Float], sampleRateHz: Int) -> Bool {
        StreamingSilenceChunker.containsSpeech(
            samples: samples,
            sampleRateHz: sampleRateHz,
            threshold: defaultPreASRSilenceRMSThreshold
        )
    }

    /// Joins non-empty trimmed chunk/utterance transcripts with single-space separation.
    public static func joinTranscripts(_ parts: [String]) -> String {
        parts
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
            .joined(separator: " ")
    }

    /// Extracts `(firstSegmentTimestamp, maxSegmentEndTime)` from `SFTranscriptionSegment` timings,
    /// returning `(nil, nil)` when segments carry unpopulated zero timings (`timestamp == 0 && duration == 0`).
    public static func extractSegmentTimings(
        _ segments: [(timestamp: TimeInterval, duration: TimeInterval)]
    ) -> (firstSegmentTimestamp: TimeInterval?, maxSegmentEndTime: TimeInterval?) {
        let populated = segments.filter {
            $0.timestamp.isFinite && $0.duration.isFinite
                && $0.timestamp >= 0 && $0.duration >= 0
                && ($0.timestamp + $0.duration).isFinite
                && ($0.timestamp > 0 || $0.duration > 0)
        }
        guard let first = populated.first?.timestamp,
              let maxEnd = populated.map({ $0.timestamp + $0.duration }).max() else {
            return (nil, nil)
        }
        return (first, maxEnd)
    }

    /// Computes dynamic per-chunk recognition timeout `max(minTimeout, min(maxTimeout, chunkDurationSec * 1.5))`,
    /// capped strictly below `SpeakUIActions`'s 30 s RPC timeout by default (`12.0..24.0 s`) while honoring
    /// explicit caller overrides above `24.0 s` unless `maximumTimeoutSeconds` is explicitly provided.
    public static func perChunkTimeoutSeconds(
        chunkSampleCount: Int,
        sampleRateHz: Int,
        minimumTimeoutSeconds: TimeInterval = defaultMinimumChunkTimeoutSeconds,
        maximumTimeoutSeconds: TimeInterval? = nil
    ) -> TimeInterval {
        let safeFloor = (minimumTimeoutSeconds.isFinite && minimumTimeoutSeconds > 0)
            ? minimumTimeoutSeconds
            : defaultMinimumChunkTimeoutSeconds
        let safeCap: TimeInterval
        if let explicitCap = maximumTimeoutSeconds, explicitCap.isFinite, explicitCap > 0 {
            safeCap = explicitCap
        } else {
            safeCap = max(defaultMaximumChunkTimeoutSeconds, safeFloor)
        }
        let clampedFloor = min(safeFloor, safeCap)
        guard sampleRateHz > 0, chunkSampleCount > 0 else { return clampedFloor }
        let chunkDurationSec = Double(chunkSampleCount) / Double(sampleRateHz)
        return max(clampedFloor, min(safeCap, chunkDurationSec * 1.5))
    }

    /// Converts mono Float32 PCM samples at `sampleRateHz` into an `AVAudioPCMBuffer` (zero OS TCC).
    public static func makePCMBuffer(samples: [Float], sampleRateHz: Int) throws -> AVAudioPCMBuffer {
        try makePCMBuffer(samples: samples[...], sampleRateHz: sampleRateHz)
    }

    private static func makePCMBuffer(samples: ArraySlice<Float>, sampleRateHz: Int) throws -> AVAudioPCMBuffer {
        guard (8_000...384_000).contains(sampleRateHz) else {
            throw AppleASRError.invalidSampleRate(sampleRateHz)
        }
        guard let format = AVAudioFormat(
            commonFormat: .pcmFormatFloat32,
            sampleRate: Double(sampleRateHz),
            channels: 1,
            interleaved: false
        ),
              let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(samples.count)),
              let dst = buffer.floatChannelData?[0]
        else {
            throw AppleASRError.audioBufferCreationFailed
        }
        buffer.frameLength = AVAudioFrameCount(samples.count)
        let base = samples.startIndex
        for idx in 0..<samples.count {
            let s = samples[base + idx]
            dst[idx] = s.isFinite ? min(max(s, -1.0), 1.0) : 0.0
        }
        return buffer
    }

    public func transcribe(samples: [Float], sampleRateHz: Int, language: String) throws -> TranscriptionResult {
        guard (8_000...384_000).contains(sampleRateHz) else {
            throw AppleASRError.invalidSampleRate(sampleRateHz)
        }
        guard !samples.isEmpty else {
            return TranscriptionResult(text: "", language: language, computeUnits: computeUnitsName, confidence: 1.0)
        }
        // Pre-ASR VAD short-circuit avoids spinning up SFSpeechRecognizer on pure silence / room floor.
        guard Self.containsSpeechForASR(samples: samples, sampleRateHz: sampleRateHz) else {
            return TranscriptionResult(text: "", language: language, computeUnits: computeUnitsName, confidence: 1.0)
        }
        let auth = SFSpeechRecognizer.authorizationStatus()
        guard auth == .authorized else {
            throw AppleASRError.notAuthorized(Self.authorizationStatusName(auth))
        }
        let recognizer = try resolveOnDeviceRecognizer(language: language)
        let contextualStrings = glossaryCache.load(from: SpeakGlossary.defaultGlossaryURL())

        let chunks = AudioChunker.splitAtSilenceValleys(samples: samples, sampleRateHz: Double(sampleRateHz))
        let resolvedLocaleID = recognizer.locale.identifier
        let units = computeUnitsName
        let sliceFrames = max(1, Int((Double(sampleRateHz) * 0.25).rounded()))

        var chunkTranscripts: [String] = []
        var chunkConfidences: [Double] = []
        var lastEmptyTimeoutSec: TimeInterval?

        for (chunkIdx, chunk) in chunks.enumerated() where !chunk.isEmpty {
            if chunks.count > 1, !Self.containsSpeechForASR(samples: chunk, sampleRateHz: sampleRateHz) {
                continue
            }
            let chunkTimeout = Self.perChunkTimeoutSeconds(
                chunkSampleCount: chunk.count,
                sampleRateHz: sampleRateHz,
                minimumTimeoutSeconds: timeoutSeconds
            )
            let chunkOutcome = try recognizeChunk(
                chunk: chunk,
                sampleRateHz: sampleRateHz,
                sliceFrames: sliceFrames,
                chunkTimeout: chunkTimeout,
                recognizer: recognizer,
                contextualStrings: contextualStrings
            )

            switch chunkOutcome {
            case .completed(let text, let confidence, _):
                if !text.isEmpty {
                    chunkTranscripts.append(text)
                    chunkConfidences.append(confidence)
                }
            case .timedOutEmpty(let waitedSeconds):
                lastEmptyTimeoutSec = waitedSeconds
                let msg = "[owo-speak] WARNING: AppleOnDeviceASREngine chunk \(chunkIdx + 1)/\(chunks.count) timed out after \(String(format: "%.1f", waitedSeconds))s with empty transcript on non-silent audio.\n"
                FileHandle.standardError.write(Data(msg.utf8))
            }
        }

        let joinedText = Self.joinTranscripts(chunkTranscripts)
        if joinedText.isEmpty, let timedOutAfter = lastEmptyTimeoutSec {
            throw AppleASRError.timeout(timedOutAfter)
        }
        let avgConfidence = chunkConfidences.isEmpty
            ? 1.0
            : chunkConfidences.reduce(0.0, +) / Double(chunkConfidences.count)
        return TranscriptionResult(
            text: joinedText,
            language: resolvedLocaleID,
            computeUnits: units,
            confidence: avgConfidence
        )
    }

    /// Default brief leading silence (~100 ms) prepended to ASR chunks so opening phonemes are not clipped.
    public static let defaultLeadingSilenceSeconds: TimeInterval = 0.10
    /// Default brief trailing silence (~250 ms) appended before `request.endAudio()` so final syllables flush cleanly.
    public static let defaultTrailingSilenceSeconds: TimeInterval = 0.25
    /// Upper clamp for silence padding durations to prevent `Double -> Int` overflow traps on untrusted inputs.
    public static let maxSilencePaddingSeconds: TimeInterval = 10.0

    /// Pads `samples` with brief leading and trailing zero-valued silence frames for `SFSpeechAudioBufferRecognitionRequest`.
    public static func padChunkWithSilence(
        samples: [Float],
        sampleRateHz: Int,
        leadingSilenceSeconds: TimeInterval = defaultLeadingSilenceSeconds,
        trailingSilenceSeconds: TimeInterval = defaultTrailingSilenceSeconds
    ) -> [Float] {
        guard !samples.isEmpty, sampleRateHz > 0 else { return samples }
        let clampedRate = min(sampleRateHz, 384_000)
        let safeLeading = (leadingSilenceSeconds.isFinite && leadingSilenceSeconds > 0)
            ? min(leadingSilenceSeconds, maxSilencePaddingSeconds)
            : 0
        let safeTrailing = (trailingSilenceSeconds.isFinite && trailingSilenceSeconds > 0)
            ? min(trailingSilenceSeconds, maxSilencePaddingSeconds)
            : 0
        let leadingCount = Int((Double(clampedRate) * safeLeading).rounded())
        let trailingCount = Int((Double(clampedRate) * safeTrailing).rounded())
        guard leadingCount > 0 || trailingCount > 0 else { return samples }

        let (sum1, overflow1) = leadingCount.addingReportingOverflow(samples.count)
        let (totalCount, overflow2) = sum1.addingReportingOverflow(trailingCount)
        guard !overflow1, !overflow2 else { return samples }

        var padded = [Float]()
        padded.reserveCapacity(totalCount)
        if leadingCount > 0 {
            padded.append(contentsOf: repeatElement(Float(0.0), count: leadingCount))
        }
        padded.append(contentsOf: samples)
        if trailingCount > 0 {
            padded.append(contentsOf: repeatElement(Float(0.0), count: trailingCount))
        }
        return padded
    }

    /// Streams silence-padded PCM slices to `append` in chunks of at most `sliceFrames` frames.
    static func streamPaddedChunkBuffers(
        chunk: [Float],
        sampleRateHz: Int,
        sliceFrames: Int,
        append: (AVAudioPCMBuffer) -> Void
    ) throws {
        let padded = padChunkWithSilence(samples: chunk, sampleRateHz: sampleRateHz)
        let effectiveSlice = max(1, sliceFrames)
        var sliceStart = 0
        while sliceStart < padded.count {
            let sliceEnd = min(padded.count, sliceStart + effectiveSlice)
            let sliceBuffer = try makePCMBuffer(samples: padded[sliceStart..<sliceEnd], sampleRateHz: sampleRateHz)
            append(sliceBuffer)
            sliceStart = sliceEnd
        }
    }

    /// Builds an on-device dictation recognition request seeded with glossary hints.
    public static func makeRecognitionRequest(
        contextualStrings: [String] = SpeakGlossary.loadContextualStrings()
    ) -> SFSpeechAudioBufferRecognitionRequest {
        let request = SFSpeechAudioBufferRecognitionRequest()
        request.requiresOnDeviceRecognition = true
        request.shouldReportPartialResults = true
        request.addsPunctuation = true
        request.taskHint = .dictation
        request.contextualStrings = contextualStrings
        return request
    }

    private func recognizeChunk(
        chunk: [Float],
        sampleRateHz: Int,
        sliceFrames: Int,
        chunkTimeout: TimeInterval,
        recognizer: SFSpeechRecognizer,
        contextualStrings: [String]
    ) throws -> AppleChunkRecognitionOutcome {
        let request = Self.makeRecognitionRequest(contextualStrings: contextualStrings)
        let chunkDurationSec = sampleRateHz > 0 ? (Double(chunk.count) / Double(sampleRateHz)) : 0.0
        let waitController = AppleRecognitionWaitController(
            quiescenceSeconds: postEndAudioQuiescenceSeconds,
            chunkDurationSec: chunkDurationSec
        )

        let task = recognizer.recognitionTask(with: request) { result, error in
            if let result {
                let text = result.bestTranscription.formattedString.trimmingCharacters(in: .whitespacesAndNewlines)
                let segments = result.bestTranscription.segments
                let timings = Self.extractSegmentTimings(segments.map { ($0.timestamp, $0.duration) })
                let hasMetadata = result.speechRecognitionMetadata != nil
                let avgConfidence: Double
                if segments.isEmpty {
                    avgConfidence = 1.0
                } else {
                    avgConfidence = segments.reduce(0.0) { $0 + Double($1.confidence) } / Double(segments.count)
                }
                waitController.observePartial(
                    text: text,
                    firstSegmentTimestamp: timings.firstSegmentTimestamp,
                    maxSegmentEndTime: timings.maxSegmentEndTime,
                    hasMetadata: hasMetadata,
                    confidence: avgConfidence,
                    isFinal: result.isFinal
                )
                if result.isFinal {
                    return
                }
            }
            if let error {
                let nsErr = error as NSError
                waitController.observeError(code: nsErr.code, description: error.localizedDescription)
            }
        }

        // Attach the task before feeding silence-padded ~0.25s slices and EOF so early final/error callbacks cannot race.
        do {
            try Self.streamPaddedChunkBuffers(
                chunk: chunk,
                sampleRateHz: sampleRateHz,
                sliceFrames: sliceFrames
            ) { sliceBuffer in
                request.append(sliceBuffer)
            }
        } catch {
            waitController.cancel()
            task.cancel()
            throw error
        }
        request.endAudio()
        waitController.markEndAudio()

        return try withExtendedLifetime((recognizer, request, task, callbackQueue)) {
            try waitController.wait(timeout: chunkTimeout) {
                task.cancel()
            }
        }
    }

    private func resolveOnDeviceRecognizer(language: String) throws -> SFSpeechRecognizer {
        let trimmed = language.trimmingCharacters(in: .whitespacesAndNewlines)
        var candidates: [Locale] = []
        if trimmed.isEmpty || trimmed.lowercased() == "en" {
            candidates.append(Locale(identifier: "en-US"))
            candidates.append(Locale(identifier: "en"))
        } else {
            candidates.append(Locale(identifier: trimmed))
        }
        candidates.append(Locale.current)

        for locale in candidates {
            let key = Locale.identifier(.icu, from: locale.identifier)
            // Snapshot under cacheLock and query Speech.framework XPC properties outside the lock so evictIdle never blocks.
            if let existing = cacheLock.withLock({ cachedRecognizers[key] }) {
                if existing.supportsOnDeviceRecognition && existing.isAvailable {
                    return existing
                }
                cacheLock.withLock {
                    if cachedRecognizers[key] === existing {
                        cachedRecognizers.removeValue(forKey: key)
                    }
                }
            }
            if let recognizer = SFSpeechRecognizer(locale: locale),
               recognizer.supportsOnDeviceRecognition,
               recognizer.isAvailable {
                recognizer.queue = callbackQueue
                cacheLock.withLock {
                    if cachedRecognizers.count >= Self.maxCachedRecognizers {
                        cachedRecognizers.removeAll(keepingCapacity: false)
                    }
                    cachedRecognizers[key] = recognizer
                }
                return recognizer
            }
        }
        throw AppleASRError.onDeviceUnavailable(trimmed.isEmpty ? Locale.current.identifier : trimmed)
    }

    private static func authorizationStatusName(_ status: SFSpeechRecognizerAuthorizationStatus) -> String {
        switch status {
        case .notDetermined: return "notDetermined"
        case .denied: return "denied"
        case .restricted: return "restricted"
        case .authorized: return "authorized"
        @unknown default: return "unknown"
        }
    }
}

/// Outcome of waiting for one on-device recognition chunk to finish.
internal enum AppleChunkRecognitionOutcome: Sendable, Equatable {
    case completed(text: String, confidence: Double, completedByQuiescence: Bool)
    case timedOutEmpty(TimeInterval)
}

/// Testable post-`endAudio()` quiescence & timeout state machine for `AppleOnDeviceASREngine`.
///
/// Arms the quiescence timer ONLY after `markEndAudio()` AND at least one non-empty partial transcript
/// has arrived, resetting on forward progress (text, segment timing, metadata, or pause-reset) and using
/// a wider in-progress window while decoded timestamps lag behind a long chunk's duration.
internal final class AppleRecognitionWaitController: @unchecked Sendable {
    private static let quiescenceQueue = DispatchQueue(
        label: "dev.owo-workshop.owo-speak.asr-quiescence",
        qos: .userInitiated
    )
    static let defaultInProgressQuiescenceSeconds: TimeInterval = 2.5

    private let lock = NSLock()
    private let semaphore = DispatchSemaphore(value: 0)
    private let quiescenceSeconds: TimeInterval
    private let inProgressQuiescenceSeconds: TimeInterval
    private let chunkDurationSec: TimeInterval

    private var accumulator = AppleTranscriptAccumulator()
    private var latestConfidence: Double = 1.0
    private var lastObservedCombinedText: String = ""
    private var lastObservedMaxEndTime: TimeInterval = 0.0
    private var lastObservedHasMetadata = false
    private var endAudioCalled = false
    private var shouldCancelTask = false
    private var outcome: Result<AppleChunkRecognitionOutcome, AppleASRError>?
    private var quiescenceTimer = IdleTimerSlot()

    init(
        quiescenceSeconds: TimeInterval = AppleOnDeviceASREngine.defaultPostEndAudioQuiescenceSeconds,
        chunkDurationSec: TimeInterval = 0.0,
        inProgressQuiescenceSeconds: TimeInterval = defaultInProgressQuiescenceSeconds
    ) {
        self.quiescenceSeconds = (quiescenceSeconds.isFinite && quiescenceSeconds > 0)
            ? min(quiescenceSeconds, 10.0)
            : 0.0
        self.chunkDurationSec = (chunkDurationSec.isFinite && chunkDurationSec > 0) ? chunkDurationSec : 0.0
        self.inProgressQuiescenceSeconds = (inProgressQuiescenceSeconds.isFinite && inProgressQuiescenceSeconds > 0)
            ? min(inProgressQuiescenceSeconds, 10.0)
            : Self.defaultInProgressQuiescenceSeconds
    }

    deinit {
        let timer = lock.withLock { quiescenceTimer.cancel() }
        timer?.cancel()
    }

    func observePartial(
        text: String,
        firstSegmentTimestamp: TimeInterval?,
        maxSegmentEndTime: TimeInterval?,
        hasMetadata: Bool,
        confidence: Double,
        isFinal: Bool
    ) {
        let (timerToCancel, shouldSignal): (DispatchSourceTimer?, Bool) = lock.withLock {
            guard outcome == nil else { return (nil, false) }
            accumulator.observe(
                text: text,
                firstSegmentTimestamp: firstSegmentTimestamp,
                maxSegmentEndTime: maxSegmentEndTime,
                hasMetadata: hasMetadata
            )
            if !text.isEmpty {
                latestConfidence = confidence
            }
            let combined = accumulator.combinedTranscript()
            if isFinal {
                return finishLocked(
                    .success(.completed(text: combined, confidence: latestConfidence, completedByQuiescence: false)),
                    cancelTask: false
                )
            }
            let textChanged = !combined.isEmpty && combined != lastObservedCombinedText
            let timingAdvanced = (maxSegmentEndTime ?? 0.0) > lastObservedMaxEndTime + 0.05
            let metadataFlipped = hasMetadata && !lastObservedHasMetadata
            let pauseResetObserved = text.isEmpty && !lastObservedCombinedText.isEmpty
            if textChanged { lastObservedCombinedText = combined }
            if let maxEnd = maxSegmentEndTime, maxEnd.isFinite, maxEnd > lastObservedMaxEndTime {
                lastObservedMaxEndTime = maxEnd
            }
            if hasMetadata { lastObservedHasMetadata = true }
            if endAudioCalled,
               quiescenceSeconds > 0,
               !combined.isEmpty,
               (textChanged || timingAdvanced || metadataFlipped || pauseResetObserved)
            {
                return (scheduleQuiescenceTimerLocked(), false)
            }
            return (nil, false)
        }
        timerToCancel?.cancel()
        if shouldSignal {
            semaphore.signal()
        }
    }

    func observeError(code: Int, description: String) {
        let (timerToCancel, shouldSignal): (DispatchSourceTimer?, Bool) = lock.withLock {
            guard outcome == nil else { return (nil, false) }
            // Speech.framework emits code 1110 ("No speech detected") for silent audio; return accumulated transcript cleanly.
            if code == 1110 || description.lowercased().contains("no speech") {
                return finishLocked(
                    .success(.completed(
                        text: accumulator.combinedTranscript(),
                        confidence: latestConfidence,
                        completedByQuiescence: false
                    )),
                    cancelTask: false
                )
            }
            return finishLocked(.failure(.recognitionFailed(description)), cancelTask: false)
        }
        timerToCancel?.cancel()
        if shouldSignal {
            semaphore.signal()
        }
    }

    func markEndAudio() {
        let timerToCancel: DispatchSourceTimer? = lock.withLock {
            guard outcome == nil else { return nil }
            endAudioCalled = true
            let combined = accumulator.combinedTranscript()
            if !combined.isEmpty {
                lastObservedCombinedText = combined
                if quiescenceSeconds > 0 {
                    return scheduleQuiescenceTimerLocked()
                }
            }
            return nil
        }
        timerToCancel?.cancel()
    }

    func cancel() {
        let (timerToCancel, shouldSignal): (DispatchSourceTimer?, Bool) = lock.withLock {
            finishLocked(.failure(.recognitionFailed("recognition cancelled")), cancelTask: true)
        }
        timerToCancel?.cancel()
        if shouldSignal {
            semaphore.signal()
        }
    }

    func wait(timeout: TimeInterval, onCancel: () -> Void) throws -> AppleChunkRecognitionOutcome {
        let safeTimeout = (timeout.isFinite && timeout > 0) ? min(timeout, 3_600.0) : 0.0
        let waitResult = semaphore.wait(timeout: .now() + safeTimeout)
        let (timerToCancel, needsCancel, finalOutcome): (
            DispatchSourceTimer?,
            Bool,
            Result<AppleChunkRecognitionOutcome, AppleASRError>?
        ) = lock.withLock {
            if waitResult == .timedOut, outcome == nil {
                let latestText = accumulator.combinedTranscript()
                let resolved: AppleChunkRecognitionOutcome = latestText.isEmpty
                    ? .timedOutEmpty(safeTimeout)
                    : .completed(text: latestText, confidence: latestConfidence, completedByQuiescence: false)
                let (prev, _) = finishLocked(.success(resolved), cancelTask: true)
                return (prev, true, outcome)
            }
            return (quiescenceTimer.cancel(), shouldCancelTask, outcome)
        }
        timerToCancel?.cancel()
        if needsCancel {
            onCancel()
        }
        guard let finalOutcome else {
            throw AppleASRError.recognitionFailed("recognition task ended without producing a result")
        }
        return try finalOutcome.get()
    }

    private func finishLocked(
        _ value: Result<AppleChunkRecognitionOutcome, AppleASRError>,
        cancelTask: Bool
    ) -> (DispatchSourceTimer?, Bool) {
        let prev = quiescenceTimer.cancel()
        guard outcome == nil else { return (prev, false) }
        outcome = value
        shouldCancelTask = cancelTask
        return (prev, true)
    }

    private func effectiveQuiescenceDelayLocked() -> TimeInterval {
        // When Apple reports real segment timings that still trail far behind a long chunk's duration,
        // use a wider progress-stall window so mid-chunk pauses or ANE batches do not silently truncate audio.
        if chunkDurationSec > 3.0,
           lastObservedMaxEndTime > 0.0,
           lastObservedMaxEndTime < chunkDurationSec - 1.5
        {
            return max(quiescenceSeconds, inProgressQuiescenceSeconds)
        }
        return quiescenceSeconds
    }

    private func scheduleQuiescenceTimerLocked() -> DispatchSourceTimer? {
        let delay = effectiveQuiescenceDelayLocked()
        return quiescenceTimer.schedule(
            delaySeconds: delay,
            queue: Self.quiescenceQueue,
            maxLeewayMs: 25
        ) { [weak self] expectedGen in
            self?.handleQuiescenceFired(expectedGeneration: expectedGen)
        }
    }

    private func handleQuiescenceFired(expectedGeneration: UInt64) {
        let (timerToCancel, shouldSignal): (DispatchSourceTimer?, Bool) = lock.withLock {
            guard outcome == nil, quiescenceTimer.generation == expectedGeneration, endAudioCalled else {
                return (nil, false)
            }
            let combined = accumulator.combinedTranscript()
            guard !combined.isEmpty else {
                return (nil, false)
            }
            return finishLocked(
                .success(.completed(text: combined, confidence: latestConfidence, completedByQuiescence: true)),
                cancelTask: true
            )
        }
        timerToCancel?.cancel()
        if shouldSignal {
            semaphore.signal()
        }
    }
}

/// Thread-safe stat- & ancestor-symlink-validated cache for `SpeakGlossary.loadContextualStrings(from:)`.
/// Avoids redundant reads/parsing per ASR chunk while preserving full `SafePathPolicy` fail-closed guarantees.
internal final class CachedGlossaryLoader: @unchecked Sendable {
    private struct FileSignature: Equatable {
        let path: String
        let exists: Bool
        let dirDev: dev_t
        let dirIno: UInt64
        let dirMode: mode_t
        let dirUid: uid_t
        let fileDev: dev_t
        let fileIno: UInt64
        let fileSize: off_t
        let fileMtimeSec: Int
        let fileMtimeNsec: Int
        let fileCtimeSec: Int
        let fileCtimeNsec: Int
        let fileMode: mode_t
        let fileUid: uid_t
    }

    private let lock = NSLock()
    private let loader: @Sendable (URL) -> [String]
    private var cachedSignature: FileSignature?
    private var cachedStrings: [String]?

    init(loader: @escaping @Sendable (URL) -> [String] = { SpeakGlossary.loadContextualStrings(from: $0) }) {
        self.loader = loader
    }

    func invalidate() {
        lock.withLock {
            cachedSignature = nil
            cachedStrings = nil
        }
    }

    func load(from url: URL) -> [String] {
        guard let preSignature = Self.statSignature(for: url) else {
            invalidate()
            return loader(url)
        }
        if let hit = lock.withLock({ cachedSignature == preSignature ? cachedStrings : nil }) {
            return hit
        }
        let fresh = loader(url)
        // Re-stat after loader(url) so mid-read mutations or symlink swaps never poison the cache (TOCTOU guard).
        if let postSignature = Self.statSignature(for: url), postSignature == preSignature {
            lock.withLock {
                cachedSignature = postSignature
                cachedStrings = fresh
            }
        } else {
            invalidate()
        }
        return fresh
    }

    private static func statSignature(for url: URL) -> FileSignature? {
        let standardizedPath = url.standardizedFileURL.path
        guard (try? SafePathPolicy.validateSafePath(standardizedPath)) != nil,
              (try? SafePathPolicy.refuseSymlinksOnAncestors(standardizedPath, allowRootAliasesOnTerminal: false)) != nil
        else {
            return nil
        }
        let parentPath = url.standardizedFileURL.deletingLastPathComponent().path
        var dirSt = Darwin.stat()
        let dirRes = Darwin.lstat(parentPath, &dirSt)
        if dirRes == 0 {
            guard (dirSt.st_mode & S_IFMT) == S_IFDIR else { return nil }
        } else if errno != ENOENT && errno != ENOTDIR {
            return nil
        }

        var fileSt = Darwin.stat()
        let fileRes = Darwin.lstat(standardizedPath, &fileSt)
        if fileRes != 0 {
            guard errno == ENOENT || errno == ENOTDIR else { return nil }
            return FileSignature(
                path: standardizedPath,
                exists: false,
                dirDev: dirRes == 0 ? dirSt.st_dev : 0,
                dirIno: dirRes == 0 ? dirSt.st_ino : 0,
                dirMode: dirRes == 0 ? dirSt.st_mode : 0,
                dirUid: dirRes == 0 ? dirSt.st_uid : 0,
                fileDev: 0,
                fileIno: 0,
                fileSize: 0,
                fileMtimeSec: 0,
                fileMtimeNsec: 0,
                fileCtimeSec: 0,
                fileCtimeNsec: 0,
                fileMode: 0,
                fileUid: 0
            )
        }

        guard dirRes == 0, (fileSt.st_mode & S_IFMT) == S_IFREG else { return nil }
        return FileSignature(
            path: standardizedPath,
            exists: true,
            dirDev: dirSt.st_dev,
            dirIno: dirSt.st_ino,
            dirMode: dirSt.st_mode,
            dirUid: dirSt.st_uid,
            fileDev: fileSt.st_dev,
            fileIno: fileSt.st_ino,
            fileSize: fileSt.st_size,
            fileMtimeSec: fileSt.st_mtimespec.tv_sec,
            fileMtimeNsec: fileSt.st_mtimespec.tv_nsec,
            fileCtimeSec: fileSt.st_ctimespec.tv_sec,
            fileCtimeNsec: fileSt.st_ctimespec.tv_nsec,
            fileMode: fileSt.st_mode,
            fileUid: fileSt.st_uid
        )
    }
}
