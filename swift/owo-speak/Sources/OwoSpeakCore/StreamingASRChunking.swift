import Foundation

/// Configuration for `StreamingSilenceChunker` controlling rolling background audio splits.
public struct StreamingSilenceChunkerConfig: Sendable, Equatable {
    /// Minimum buffered duration before a silence valley may emit a chunk (prevents splitting short utterances).
    public static let defaultMinChunkDurationSec: Double = 6.0
    /// Consecutive low-RMS silence required to cut a completed chunk after `minChunkDurationSec`.
    public static let defaultSilenceValleyDurationSec: Double = 0.40
    /// Hard upper bound (`<= AudioChunker.maxChunkSec = 28.0`) so background ASR never double-chunks or lags real time.
    public static let defaultMaxChunkDurationSec: Double = 26.0
    /// Trailing search window used to pick the lowest-RMS split point on a hard-cap cut.
    public static let defaultHardSplitSearchWindowSec: Double = 5.0
    /// RMS analysis frame duration used when scanning for a lowest-RMS split point.
    public static let defaultValleyFrameSec: Double = 0.15
    /// RMS threshold separating silence from speech (aligned with `VoiceActivityDetector.analyze`).
    public static let defaultSilenceRMSThreshold: Float = 0.015
    /// Upper clamp for duration fields to prevent `Double -> Int` overflow traps at up to 384 kHz.
    public static let maxConfigDurationSec: Double = 3_600.0

    public let minChunkDurationSec: Double
    public let silenceValleyDurationSec: Double
    public let maxChunkDurationSec: Double
    public let hardSplitSearchWindowSec: Double
    public let valleyFrameSec: Double
    public let silenceRMSThreshold: Float

    public init(
        minChunkDurationSec: Double = defaultMinChunkDurationSec,
        silenceValleyDurationSec: Double = defaultSilenceValleyDurationSec,
        maxChunkDurationSec: Double = defaultMaxChunkDurationSec,
        hardSplitSearchWindowSec: Double = defaultHardSplitSearchWindowSec,
        valleyFrameSec: Double = defaultValleyFrameSec,
        silenceRMSThreshold: Float = defaultSilenceRMSThreshold
    ) {
        let safeMin = (minChunkDurationSec.isFinite && minChunkDurationSec > 0)
            ? min(minChunkDurationSec, Self.maxConfigDurationSec)
            : Self.defaultMinChunkDurationSec
        let safeSilence = (silenceValleyDurationSec.isFinite && silenceValleyDurationSec > 0)
            ? min(silenceValleyDurationSec, Self.maxConfigDurationSec)
            : Self.defaultSilenceValleyDurationSec
        let safeMaxRaw = (maxChunkDurationSec.isFinite && maxChunkDurationSec > 0)
            ? min(maxChunkDurationSec, Self.maxConfigDurationSec)
            : Self.defaultMaxChunkDurationSec
        let safeMax = max(safeMin, safeMaxRaw)
        let safeSearch = (hardSplitSearchWindowSec.isFinite && hardSplitSearchWindowSec >= 0)
            ? min(hardSplitSearchWindowSec, Self.maxConfigDurationSec)
            : Self.defaultHardSplitSearchWindowSec
        let safeValley = (valleyFrameSec.isFinite && valleyFrameSec > 0)
            ? min(valleyFrameSec, Self.maxConfigDurationSec)
            : Self.defaultValleyFrameSec
        let safeThreshold = (silenceRMSThreshold.isFinite && silenceRMSThreshold > 0)
            ? silenceRMSThreshold
            : Self.defaultSilenceRMSThreshold

        self.minChunkDurationSec = safeMin
        self.silenceValleyDurationSec = safeSilence
        self.maxChunkDurationSec = safeMax
        self.hardSplitSearchWindowSec = safeSearch
        self.valleyFrameSec = safeValley
        self.silenceRMSThreshold = safeThreshold
    }
}

/// Completed audio chunk emitted by `StreamingSilenceChunker` with exact offsets into the capture stream.
public struct EmittedAudioChunk: Sendable, Equatable {
    public enum SplitReason: String, Sendable, Equatable {
        case silenceValley
        case maxDurationHardCap
    }

    public let samples: [Float]
    public let sampleRateHz: Int
    public let startSampleOffset: Int
    public let endSampleOffset: Int
    public let reason: SplitReason
}

/// Pure rolling silence-valley chunker that incrementally partitions live `AudioFrame`s
/// into completed chunks while maintaining exact sample-offset continuity (`dispatchedSampleEnd`).
///
/// Invariant: for every sequence of frames appended, `emitted.flatMap(\.samples) + bufferedSamples`
/// equals the exact concatenation of all appended frame samples, with zero dropped or duplicated samples.
public struct StreamingSilenceChunker: Sendable, Equatable {
    /// Micro-window size (50 ms) for incremental RMS silence-valley tracking independent of tap buffer cadence.
    static let microWindowDurationSec: Double = 0.05

    public let config: StreamingSilenceChunkerConfig
    public private(set) var sampleRateHz: Int
    public private(set) var dispatchedSampleEnd: Int = 0
    public private(set) var bufferedSamples: [Float] = []

    private var scannedOffset: Int = 0
    private var bufferedHasSpeech: Bool = false
    private var trailingSilenceSamples: Int = 0

    public init(
        config: StreamingSilenceChunkerConfig = StreamingSilenceChunkerConfig(),
        sampleRateHz: Int = 16_000
    ) {
        self.config = config
        self.sampleRateHz = (8_000...384_000).contains(sampleRateHz) ? sampleRateHz : 16_000
    }

    /// Appends a live `AudioFrame` and returns any completed chunks ready for background ASR.
    public mutating func append(frame: AudioFrame) -> [EmittedAudioChunk] {
        // Only adopt a new sample rate when the buffer is empty so two rates never mix inside one chunk.
        if bufferedSamples.isEmpty, (8_000...384_000).contains(frame.sampleRateHz) {
            sampleRateHz = frame.sampleRateHz
        }
        guard !frame.samples.isEmpty else { return [] }

        bufferedSamples.append(contentsOf: frame.samples)
        let rate = Double(sampleRateHz)

        let minChunkSamples = max(1, Int((config.minChunkDurationSec * rate).rounded()))
        let silenceValleySamples = max(1, Int((config.silenceValleyDurationSec * rate).rounded()))
        let maxChunkSamples = max(minChunkSamples, Int((config.maxChunkDurationSec * rate).rounded()))
        let searchWindowSamples = max(0, Int((config.hardSplitSearchWindowSec * rate).rounded()))
        let valleyFrameSamples = max(1, Int((config.valleyFrameSec * rate).rounded()))
        let microWindowSamples = max(
            1,
            min(silenceValleySamples, Int((Self.microWindowDurationSec * rate).rounded()))
        )

        var emitted: [EmittedAudioChunk] = []

        while scannedOffset + microWindowSamples <= bufferedSamples.count {
            let windowEnd = scannedOffset + microWindowSamples
            let rms = Self.windowRMS(bufferedSamples, start: scannedOffset, end: windowEnd)
            if rms < config.silenceRMSThreshold {
                trailingSilenceSamples += microWindowSamples
            } else {
                bufferedHasSpeech = true
                trailingSilenceSamples = 0
            }
            scannedOffset = windowEnd

            if scannedOffset >= minChunkSamples,
               bufferedHasSpeech,
               trailingSilenceSamples >= silenceValleySamples {
                emitted.append(emitPrefix(length: scannedOffset, reason: .silenceValley))
                continue
            }

            if scannedOffset >= maxChunkSamples {
                // Clamp `searchEnd` to `maxChunkSamples` so chunks never exceed the configured cap even when
                // `maxChunkSamples` is not an exact multiple of `microWindowSamples`.
                let searchEnd = min(bufferedSamples.count, maxChunkSamples)
                let boundedWindow = min(searchWindowSamples, max(0, searchEnd - 1))
                let searchStart = max(1, searchEnd - boundedWindow)
                let targetIdx = searchStart + (searchEnd - searchStart) / 2

                let rawSplit: Int
                if searchStart >= searchEnd {
                    rawSplit = searchEnd
                } else {
                    rawSplit = AudioChunker.findLowestRMSValleySplit(
                        samples: bufferedSamples,
                        searchStart: searchStart,
                        searchEnd: searchEnd,
                        targetIdx: targetIdx,
                        valleySamples: valleyFrameSamples
                    )
                }
                let splitLength = min(searchEnd, max(1, rawSplit))
                emitted.append(emitPrefix(length: splitLength, reason: .maxDurationHardCap))
            }
        }

        return emitted
    }

    /// Returns `true` if any 50 ms micro-window (or the full slice when shorter) reaches `threshold` RMS.
    /// Avoids diluting brief valid words inside 6–26 s silence-padded chunks.
    public static func containsSpeech(
        samples: [Float],
        sampleRateHz: Int,
        threshold: Float = StreamingSilenceChunkerConfig.defaultSilenceRMSThreshold
    ) -> Bool {
        guard !samples.isEmpty else { return false }
        let safeRate = (8_000...384_000).contains(sampleRateHz) ? sampleRateHz : 16_000
        let windowLen = max(1, Int((microWindowDurationSec * Double(safeRate)).rounded()))
        var start = 0
        while start < samples.count {
            let end = min(samples.count, start + windowLen)
            if windowRMS(samples, start: start, end: end) >= threshold {
                return true
            }
            start = end
        }
        return false
    }

    fileprivate mutating func clearBuffer() {
        bufferedSamples.removeAll(keepingCapacity: false)
        scannedOffset = 0
        bufferedHasSpeech = false
        trailingSilenceSamples = 0
    }

    private mutating func emitPrefix(length: Int, reason: EmittedAudioChunk.SplitReason) -> EmittedAudioChunk {
        let clampedLength = min(bufferedSamples.count, max(1, length))
        let chunkSamples = Array(bufferedSamples[0..<clampedLength])
        let startOffset = dispatchedSampleEnd
        let endOffset = startOffset + clampedLength
        dispatchedSampleEnd = endOffset

        if clampedLength < bufferedSamples.count {
            bufferedSamples = Array(bufferedSamples[clampedLength...])
        } else {
            bufferedSamples.removeAll(keepingCapacity: false)
        }
        scannedOffset = 0
        bufferedHasSpeech = false
        trailingSilenceSamples = 0

        return EmittedAudioChunk(
            samples: chunkSamples,
            sampleRateHz: sampleRateHz,
            startSampleOffset: startOffset,
            endSampleOffset: endOffset,
            reason: reason
        )
    }

    private static func windowRMS(_ samples: [Float], start: Int, end: Int) -> Float {
        guard start < end else { return 0.0 }
        var sumSq: Double = 0.0
        for idx in start..<end {
            let raw = samples[idx]
            let finite = raw.isFinite ? Double(raw) : 0.0
            sumSq += finite * finite
        }
        let rms = sqrt(sumSq / Double(end - start))
        return rms.isFinite ? Float(rms) : 0.0
    }
}

/// Serial background chunk transcription session for an active dictation or meeting capture.
///
/// Feeds live `AudioFrame`s into `StreamingSilenceChunker` and runs `ASREngine.transcribe` on completed
/// chunks over a dedicated serial `DispatchQueue` while listening continues. On `finish(...)`, waits for
/// any in-flight chunks, transcribes only the trailing non-silent slice past `dispatchedSampleEnd`, and
/// joins transcripts with suffix-prefix overlap deduplication.
final class StreamingASRSession: @unchecked Sendable {
    private struct CompletedChunkResult {
        let index: Int
        let result: TranscriptionResult
    }

    private let lock = NSLock()
    private let workerQueue = DispatchQueue(
        label: "dev.owo-workshop.owo-speak.streaming-asr",
        qos: .userInitiated
    )
    private let workerGroup = DispatchGroup()
    private let asrEngine: any ASREngine
    private let language: String

    private var chunker: StreamingSilenceChunker
    private var isCancelled: Bool = false
    private var isFinished: Bool = false
    private var nextChunkIndex: Int = 0
    private var completedResults: [CompletedChunkResult] = []
    private var firstError: (any Error)?

    init(
        asrEngine: any ASREngine,
        language: String,
        chunkerConfig: StreamingSilenceChunkerConfig = StreamingSilenceChunkerConfig(),
        initialSampleRateHz: Int = 16_000
    ) {
        self.asrEngine = asrEngine
        self.language = language
        self.chunker = StreamingSilenceChunker(config: chunkerConfig, sampleRateHz: initialSampleRateHz)
    }

    /// Ingests a live `AudioFrame` without blocking on background ASR execution.
    func ingest(frame: AudioFrame) {
        let jobsToDispatch: [(index: Int, chunk: EmittedAudioChunk)] = lock.withLock {
            guard !isCancelled, !isFinished else { return [] }
            let emitted = chunker.append(frame: frame)
            guard !emitted.isEmpty else { return [] }

            var jobs: [(Int, EmittedAudioChunk)] = []
            for chunk in emitted {
                let hasSpeech = StreamingSilenceChunker.containsSpeech(
                    samples: chunk.samples,
                    sampleRateHz: chunk.sampleRateHz,
                    threshold: chunker.config.silenceRMSThreshold
                )
                guard hasSpeech else { continue }
                let idx = nextChunkIndex
                nextChunkIndex += 1
                workerGroup.enter()
                jobs.append((idx, chunk))
            }
            return jobs
        }

        guard !jobsToDispatch.isEmpty else { return }
        // Capture `workerGroup` strongly so every `enter()` balances with `leave()` even if `self` deinits early.
        let group = workerGroup
        let engine = asrEngine
        let lang = language
        for (idx, chunk) in jobsToDispatch {
            workerQueue.async { [weak self] in
                defer { group.leave() }
                guard let self else { return }

                let shouldSkip: Bool = self.lock.withLock {
                    self.isCancelled || self.firstError != nil
                }
                guard !shouldSkip else { return }

                do {
                    let result = try engine.transcribe(
                        samples: chunk.samples,
                        sampleRateHz: chunk.sampleRateHz,
                        language: lang
                    )
                    self.lock.withLock {
                        guard !self.isCancelled else { return }
                        self.completedResults.append(CompletedChunkResult(index: idx, result: result))
                    }
                } catch {
                    self.lock.withLock {
                        guard !self.isCancelled, self.firstError == nil else { return }
                        self.firstError = error
                    }
                }
            }
        }
    }

    /// Marks the session cancelled immediately so queued chunks skip without running and late completions are ignored.
    func cancel() {
        lock.withLock {
            isCancelled = true
            chunker.clearBuffer()
            completedResults.removeAll(keepingCapacity: false)
            firstError = nil
        }
    }

    /// Completes transcription for `allCapturedSamples`, falling back to a single direct `asrEngine.transcribe`
    /// call when zero chunks were dispatched during capture (`dispatchedSampleEnd == 0`).
    func finish(
        allCapturedSamples: [Float],
        sampleRateHz: Int,
        language: String
    ) throws -> TranscriptionResult {
        let snapshot: (dispatchedEnd: Int, silenceThreshold: Float, cancelled: Bool) = lock.withLock {
            isFinished = true
            let end = chunker.dispatchedSampleEnd
            let threshold = chunker.config.silenceRMSThreshold
            chunker.clearBuffer()
            return (end, threshold, isCancelled)
        }

        if snapshot.cancelled {
            return TranscriptionResult(
                text: "",
                language: language,
                computeUnits: asrEngine.computeUnitsName,
                confidence: 1.0
            )
        }

        // Preserve 100% backward compatibility for short utterances and non-streaming mock capture sources.
        if snapshot.dispatchedEnd == 0 {
            return try asrEngine.transcribe(
                samples: allCapturedSamples,
                sampleRateHz: sampleRateHz,
                language: language
            )
        }

        workerGroup.wait()

        let (backgroundResults, backgroundError, cancelledNow): ([CompletedChunkResult], (any Error)?, Bool) = lock.withLock {
            (completedResults, firstError, isCancelled)
        }
        if cancelledNow {
            return TranscriptionResult(
                text: "",
                language: language,
                computeUnits: asrEngine.computeUnitsName,
                confidence: 1.0
            )
        }
        if let backgroundError {
            throw backgroundError
        }

        var orderedResults = backgroundResults
            .sorted(by: { $0.index < $1.index })
            .map(\.result)

        // Clamp safely in case a custom capture source returns fewer samples than it emitted via `onFrame`.
        let safeOffset = min(max(0, snapshot.dispatchedEnd), allCapturedSamples.count)
        let trailingSamples = Array(allCapturedSamples[safeOffset...])
        if !trailingSamples.isEmpty {
            let tailHasSpeech = StreamingSilenceChunker.containsSpeech(
                samples: trailingSamples,
                sampleRateHz: sampleRateHz,
                threshold: snapshot.silenceThreshold
            )
            if tailHasSpeech {
                let trailingResult = try asrEngine.transcribe(
                    samples: trailingSamples,
                    sampleRateHz: sampleRateHz,
                    language: language
                )
                orderedResults.append(trailingResult)
            }
        }

        let joinedText = AppleTranscriptAccumulator.joinDeduplicatedTranscripts(orderedResults.map(\.text))
        let nonEmptyConfidences = orderedResults.compactMap { res -> Double? in
            res.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : res.confidence
        }
        let avgConfidence = nonEmptyConfidences.isEmpty
            ? 1.0
            : nonEmptyConfidences.reduce(0.0, +) / Double(nonEmptyConfidences.count)
        let resolvedLanguage = orderedResults.last?.language ?? language
        let resolvedUnits = orderedResults.last?.computeUnits ?? asrEngine.computeUnitsName

        return TranscriptionResult(
            text: joinedText,
            language: resolvedLanguage,
            computeUnits: resolvedUnits,
            confidence: avgConfidence
        )
    }
}
