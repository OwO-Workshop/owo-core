import Foundation

/// Active meeting transcription session state.
public struct MeetingSession: Sendable, Equatable, Codable {
    public let id: String
    public let title: String
    public let startedAtMs: UInt64

    public init(id: String, title: String, startedAtMs: UInt64) {
        self.id = id
        self.title = title
        self.startedAtMs = startedAtMs
    }
}

/// Core display-blind `OwO Speak` orchestration controller.
///
/// Owns dictation & meeting state transitions, Tier 3 OLED hard-mute lifecycle,
/// opt-in `.owoe` vault persistence, `AbilityManifest` v2 registration, and `owod` `service.call` dispatch.
public final class SpeakController: @unchecked Sendable {
    private let lifecycleLock = NSLock()
    private let stateLock = NSLock()
    private let startupQueue = DispatchQueue(label: "dev.owo-workshop.owo-speak.capture-startup")
    private let oledDrawer: OledOverlayDrawer
    public let vault: SpeakVault
    public let hardMute: HardMuteCoordinator
    public let audioSource: any AudioCaptureSource
    public let asrEngine: any ASREngine
    public let clock: any SpeakClock
    public let rmsShmSlot: RmsShmSlot?
    private let wallClockMs: @Sendable () -> UInt64
    private let statePublisher: (@Sendable (StatePublishParams) -> Void)?
    private let streamingChunkerConfig: StreamingSilenceChunkerConfig
    private var _onStateChange: (@Sendable (SpeakState) -> Void)?
    private var _onDictationDelivered: (@Sendable (SpeakRecord) -> Bool)?

    /// Atomic, monotonically ordered lifecycle snapshot for race-free external synchronization.
    public struct LifecycleSnapshot: Sendable, Equatable {
        public let state: SpeakState
        public let isMeetingActive: Bool
        public let sequence: UInt64

        public init(state: SpeakState, isMeetingActive: Bool, sequence: UInt64) {
            self.state = state
            self.isMeetingActive = isMeetingActive
            self.sequence = sequence
        }
    }

    private var state: SpeakState = .idle
    private var stateSequence: UInt64 = 0
    private var listeningStartedAtMs: UInt64?
    private var listeningTarget: String?
    private var listeningLanguage: String = "en"
    private var capturedSampleRateHz: Int = 16_000
    private var didReceiveFrameSampleRate: Bool = false
    private var activeStreamingSession: StreamingASRSession?
    private var lastOledDrawMs: UInt64 = 0
    private var activeOledGeneration: UInt64 = 0
    private var activeMeeting: MeetingSession?
    private var cameraOverlayEnabled: Bool = false
    private var postProcessorConfig: TranscriptPostProcessorConfig = TranscriptPostProcessorConfig()
    private var attachedRmsStreams: [UInt32: RmsShmSlot] = [:]

    public static let maxAttachedRmsStreams = 32

    public init(
        vault: SpeakVault,
        hardMute: HardMuteCoordinator,
        audioSource: any AudioCaptureSource,
        asrEngine: any ASREngine,
        clock: any SpeakClock = SystemUptimeClock(),
        rmsShmSlot: RmsShmSlot? = nil,
        statePublisher: (@Sendable (StatePublishParams) -> Void)? = nil,
        wallClockMs: @escaping @Sendable () -> UInt64 = SpeakWallClock.nowUnixMs,
        postProcessorConfig: TranscriptPostProcessorConfig = TranscriptPostProcessorConfig(),
        streamingChunkerConfig: StreamingSilenceChunkerConfig = StreamingSilenceChunkerConfig()
    ) {
        self.vault = vault
        self.hardMute = hardMute
        self.oledDrawer = OledOverlayDrawer(hardMute: hardMute)
        self.audioSource = audioSource
        self.asrEngine = asrEngine
        self.clock = clock
        self.rmsShmSlot = rmsShmSlot
        self.wallClockMs = wallClockMs
        self.statePublisher = statePublisher
        self.postProcessorConfig = postProcessorConfig
        self.streamingChunkerConfig = streamingChunkerConfig
    }

    /// Attaches a validated `stream.open` `shm` (`rms.f32x32.v1`) viewer slot to receive live 32-band RMS frames.
    @discardableResult
    public func attachRmsShmStream(streamID: UInt32, slot: RmsShmSlot) -> Bool {
        stateLock.withLock {
            guard attachedRmsStreams.count < Self.maxAttachedRmsStreams || attachedRmsStreams[streamID] != nil else {
                return false
            }
            attachedRmsStreams[streamID] = slot
            return true
        }
    }

    /// Detaches a previously attached `stream.open` `shm` viewer slot.
    public func detachRmsShmStream(streamID: UInt32) {
        stateLock.withLock {
            _ = attachedRmsStreams.removeValue(forKey: streamID)
        }
    }

    /// Detaches all `stream.open` `shm` viewer slots (called on `owod` session detach/reconnect so streams never leak past the 32-stream cap).
    public func detachAllRmsShmStreams() {
        stateLock.withLock {
            attachedRmsStreams.removeAll(keepingCapacity: false)
        }
    }

    /// Fences queued OLED overlay draws and waits for any in-flight background `hw.draw` to finish.
    public func drainPendingOverlayDraws() {
        oledDrawer.fence()
        oledDrawer.drain()
    }

    public var attachedRmsStreamCount: Int {
        stateLock.withLock { attachedRmsStreams.count }
    }

    public var onStateChange: (@Sendable (SpeakState) -> Void)? {
        get { stateLock.withLock { _onStateChange } }
        set { stateLock.withLock { _onStateChange = newValue } }
    }

    /// Optional live delivery hook invoked when a non-empty dictation transcript finishes.
    /// Returns `true` if inserted into the focused app, or `false` if only copied to clipboard.
    public var onDictationDelivered: (@Sendable (SpeakRecord) -> Bool)? {
        get { stateLock.withLock { _onDictationDelivered } }
        set { stateLock.withLock { _onDictationDelivered = newValue } }
    }

    deinit {
        oledDrawer.fence()
        let session: StreamingASRSession? = stateLock.withLock {
            let active = activeStreamingSession
            activeStreamingSession = nil
            return active
        }
        session?.cancel()
        audioSource.discardCapture()
        hardMute.exitListening(reason: "controller.deinit")
    }

    public var currentState: SpeakState {
        stateLock.withLock { state }
    }

    public var currentMeeting: MeetingSession? {
        stateLock.withLock { activeMeeting }
    }

    public var currentLifecycleSnapshot: LifecycleSnapshot {
        stateLock.withLock {
            LifecycleSnapshot(state: state, isMeetingActive: activeMeeting != nil, sequence: stateSequence)
        }
    }

    public var isCameraOverlayEnabled: Bool {
        stateLock.withLock { cameraOverlayEnabled }
    }

    public var currentPostProcessorConfig: TranscriptPostProcessorConfig {
        stateLock.withLock { postProcessorConfig }
    }

    public func setPostProcessorConfig(_ config: TranscriptPostProcessorConfig) {
        stateLock.withLock {
            postProcessorConfig = config
        }
    }

    public func setCameraOverlayEnabled(_ enabled: Bool) {
        let snapshot = stateLock.withLock { () -> (SpeakState, String?) in
            cameraOverlayEnabled = enabled
            return (state, activeMeeting?.id)
        }
        publishStateProjection(snapshot.0, meetingID: snapshot.1)
    }

    /// Re-publishes the current `SpeakState` snapshot to `owod` `StateTable` (e.g. after reconnecting).
    public func republishCurrentState() {
        let snapshot = stateLock.withLock { (state, activeMeeting?.id) }
        publishStateProjection(snapshot.0, meetingID: snapshot.1)
    }

    /// Publishes unified `StateTable` key `"permissions"` (`schema_version: 1`) under `service_id: "speak"`.
    public func publishPermissionsState(_ payload: [String: JSONValue], allRequiredGranted: Bool) {
        guard let statePublisher else { return }
        let params = StatePublishParams(
            serviceId: SpeakConstants.serviceID,
            key: "permissions",
            summaryState: allRequiredGranted ? .idle : .alert,
            payload: payload,
            hostId: "local"
        )
        statePublisher(params)
    }

    /// Builds the canonical `AbilityManifest` v2 under `service_id: "speak"` so `owo mcp` and `owo speak <action>`
    /// discover every dictation, meeting, capture, and inject capability with explicit `input_schema`.
    public static func buildAbilityManifest() -> AbilityManifest {
        let stopInputSchema: [String: JSONValue] = [
            "type": .string("object"),
            "additionalProperties": .bool(false),
            "properties": .object([
                "override_text": .object(["type": .string("string")]),
            ]),
        ]

        let idInputSchema: [String: JSONValue] = [
            "type": .string("object"),
            "additionalProperties": .bool(false),
            "required": .array([.string("id")]),
            "properties": .object(["id": .object(["type": .string("string")])]),
        ]

        let captureInputSchema: [String: JSONValue] = [
            "type": .string("object"),
            "additionalProperties": .bool(false),
            "properties": .object([
                "surface": .object(["type": .string("string")]),
                "out_path": .object(["type": .string("string")]),
                "width": .object(["type": .string("integer")]),
                "height": .object(["type": .string("integer")]),
                "scale": .object(["type": .string("number")]),
                "include_layout_rects": .object(["type": .string("boolean")]),
                "include_layout": .object(["type": .string("boolean")]),
                "host_id": .object(["type": .string("string")]),
            ]),
        ]

        let injectInputSchema: [String: JSONValue] = [
            "type": .string("object"),
            "additionalProperties": .bool(false),
            "required": .array([.string("events")]),
            "properties": .object([
                "surface": .object(["type": .string("string")]),
                "events": .object([
                    "type": .string("array"),
                    "minItems": .int(1),
                    "maxItems": .int(256),
                    "items": .object(["type": .string("object")]),
                ]),
            ]),
        ]

        let emptyObjectSchema: [String: JSONValue] = [
            "type": .string("object"),
            "additionalProperties": .bool(false),
        ]

        let listSchema: [String: JSONValue] = [
            "type": .string("object"),
            "additionalProperties": .bool(false),
            "properties": .object([
                "offset": .object(["type": .string("integer"), "minimum": .int(0)]),
            ]),
        ]

        let commands: [CommandSpec] = [
            CommandSpec(
                name: "speak.dictation_start",
                description: "Acquire Tier 3 OLED hard-mute and start local CoreML/ANE dictation.",
                inputSchema: [
                    "type": .string("object"),
                    "additionalProperties": .bool(false),
                    "properties": .object([
                        "active_target": .object(["type": .string("string")]),
                        "language": .object(["type": .string("string")]),
                    ]),
                ],
                outputSchema: [:],
                riskTier: .write
            ),
            CommandSpec(
                name: "speak.dictation_stop",
                description: "Stop dictation, release Tier 3 hard-mute, transcribe locally, and persist record.",
                inputSchema: stopInputSchema,
                outputSchema: [:],
                riskTier: .write
            ),
            CommandSpec(
                name: "speak.dictation_cancel",
                description: "Cancel active dictation or meeting and release Tier 3 OLED lease and hard-mute.",
                inputSchema: emptyObjectSchema,
                outputSchema: [:],
                riskTier: .write,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.dictation_toggle",
                description: "Toggle local dictation: start if idle, or stop and transcribe if currently listening.",
                inputSchema: [
                    "type": .string("object"),
                    "additionalProperties": .bool(false),
                    "properties": .object([
                        "active_target": .object(["type": .string("string")]),
                        "language": .object(["type": .string("string")]),
                        "override_text": .object(["type": .string("string")]),
                    ]),
                ],
                outputSchema: [:],
                riskTier: .write
            ),
            CommandSpec(
                name: "speak.dictation_list",
                description: "List persisted local dictation transcripts. Pass next_offset as offset for another page.",
                inputSchema: listSchema,
                outputSchema: [:],
                riskTier: .readOnly,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.dictation_read",
                description: "Read a persisted dictation transcript by ID.",
                inputSchema: idInputSchema,
                outputSchema: [:],
                riskTier: .readOnly,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.dictation_write",
                description: "Write or update a dictation transcript in the local 0600 or .owoe vault.",
                inputSchema: [
                    "type": .string("object"),
                    "additionalProperties": .bool(false),
                    "required": .array([.string("id"), .string("text")]),
                    "properties": .object([
                        "id": .object(["type": .string("string")]),
                        "text": .object(["type": .string("string")]),
                        "language": .object(["type": .string("string")]),
                    ]),
                ],
                outputSchema: [:],
                riskTier: .write
            ),
            CommandSpec(
                name: "speak.dictation_delete",
                description: "Delete a persisted dictation transcript by ID.",
                inputSchema: idInputSchema,
                outputSchema: [:],
                riskTier: .write
            ),
            CommandSpec(
                name: "speak.meeting_start",
                description: "Start a local meeting transcription session with Tier 3 hard-mute.",
                inputSchema: [
                    "type": .string("object"),
                    "additionalProperties": .bool(false),
                    "properties": .object([
                        "title": .object(["type": .string("string")]),
                        "language": .object(["type": .string("string")]),
                        "promote_from_dictation": .object(["type": .string("boolean")]),
                    ]),
                ],
                outputSchema: [:],
                riskTier: .write
            ),
            CommandSpec(
                name: "speak.meeting_stop",
                description: "Stop the active meeting session, transcribe audio, and save meeting transcript.",
                inputSchema: stopInputSchema,
                outputSchema: [:],
                riskTier: .write
            ),
            CommandSpec(
                name: "speak.meeting_status",
                description: "Return active meeting session metadata and current speak state.",
                inputSchema: emptyObjectSchema,
                outputSchema: [:],
                riskTier: .readOnly,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.meeting_list",
                description: "List persisted meeting transcripts. Pass next_offset as offset for another page.",
                inputSchema: listSchema,
                outputSchema: [:],
                riskTier: .readOnly,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.meeting_read",
                description: "Read a persisted meeting transcript by ID.",
                inputSchema: idInputSchema,
                outputSchema: [:],
                riskTier: .readOnly,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.meeting_delete",
                description: "Delete a persisted meeting transcript by ID.",
                inputSchema: idInputSchema,
                outputSchema: [:],
                riskTier: .write
            ),
            CommandSpec(
                name: "speak.snippet_list",
                description: "List persisted local voice snippets. Pass next_offset as offset for another page.",
                inputSchema: listSchema,
                outputSchema: [:],
                riskTier: .readOnly,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.snippet_read",
                description: "Read a persisted voice snippet by ID.",
                inputSchema: idInputSchema,
                outputSchema: [:],
                riskTier: .readOnly,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.snippet_upsert",
                description: "Create or update a local voice snippet in the 0600 or .owoe vault.",
                inputSchema: [
                    "type": .string("object"),
                    "additionalProperties": .bool(false),
                    "required": .array([.string("trigger"), .string("expansion")]),
                    "properties": .object([
                        "id": .object(["type": .string("string")]),
                        "trigger": .object(["type": .string("string")]),
                        "expansion": .object(["type": .string("string")]),
                        "enabled": .object(["type": .string("boolean")]),
                    ]),
                ],
                outputSchema: [:],
                riskTier: .write
            ),
            CommandSpec(
                name: "speak.snippet_delete",
                description: "Delete a persisted voice snippet by ID.",
                inputSchema: idInputSchema,
                outputSchema: [:],
                riskTier: .write
            ),
            CommandSpec(
                name: "speak.panel_open",
                description: "Open the OwO Speak Studio panel, optionally selecting a tab.",
                inputSchema: [
                    "type": .string("object"),
                    "additionalProperties": .bool(false),
                    "properties": .object([
                        "tab": .object([
                            "type": .string("string"),
                            "enum": .array(SpeakPanelTab.allCases.map { .string($0.rawValue) }),
                        ]),
                    ]),
                ],
                outputSchema: [:],
                riskTier: .write,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.panel_close",
                description: "Close the OwO Speak Studio panel.",
                inputSchema: emptyObjectSchema,
                outputSchema: [:],
                riskTier: .write,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.status",
                description: "Return current OwO Speak state, active skin, encryption toggle, and mute status.",
                inputSchema: emptyObjectSchema,
                outputSchema: [:],
                riskTier: .readOnly,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.capture",
                description: "Render the active SpeakSkin offscreen to an atomic 0600 PNG without Screen Recording TCC.",
                inputSchema: captureInputSchema,
                outputSchema: [:],
                riskTier: .readOnly,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.inject",
                description: "Inject deterministic in-process WAV, key, pointer, and clock events without Accessibility TCC.",
                inputSchema: injectInputSchema,
                outputSchema: [:],
                riskTier: .write
            ),
            CommandSpec(
                name: "speak.skin_set",
                description: "Set global display.biome (canonical or installed BiomePacks, 'native-minimal'/'pixel-biome' aliases, or 'auto' stale-override cleanup), subject to NATIVE_MINIMAL_ONLY guard.",
                inputSchema: [
                    "type": .string("object"),
                    "additionalProperties": .bool(false),
                    "required": .array([.string("skin")]),
                    "properties": .object(["skin": .object(["type": .string("string")])]),
                ],
                outputSchema: [:],
                riskTier: .write,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.camera_status",
                description: "Read overlay preferences and live window setup, camera discovery, permission and capture states.",
                inputSchema: emptyObjectSchema,
                outputSchema: [:],
                riskTier: .readOnly,
                idempotent: true
            ),
            CommandSpec(
                name: "speak.request_permission",
                description: "Request a macOS permission, open its System Settings pane, activate the camera extension, or recheck status.",
                inputSchema: [
                    "type": .string("object"),
                    "additionalProperties": .bool(false),
                    "required": .array([.string("permission")]),
                    "properties": .object([
                        "permission": .object([
                            "type": .string("string"),
                            "enum": .array(["microphone", "speech", "camera", "accessibility", "camera_extension"].map(JSONValue.string)),
                        ]),
                        "mode": .object([
                            "type": .string("string"),
                            "enum": .array(["auto", "prompt", "open_settings", "recheck"].map(JSONValue.string)),
                        ]),
                    ]),
                ],
                outputSchema: [:],
                riskTier: .write
            ),
            CommandSpec(
                name: "speak.setup_request",
                description: "Alias for speak.request_permission. Ask macOS for a permission, open its settings or activate the camera extension.",
                inputSchema: [
                    "type": .string("object"),
                    "additionalProperties": .bool(false),
                    "required": .array([.string("target")]),
                    "properties": .object(["target": .object([
                        "type": .string("string"),
                        "enum": .array(["microphone", "speech", "camera", "accessibility", "camera_extension"].map(JSONValue.string)),
                    ])]),
                ],
                outputSchema: [:],
                riskTier: .write
            ),
            CommandSpec(
                name: "speak.camera_overlay_set",
                description: "Enable or disable the local virtual camera overlay.",
                inputSchema: [
                    "type": .string("object"),
                    "additionalProperties": .bool(false),
                    "required": .array([.string("enabled")]),
                    "properties": .object(["enabled": .object(["type": .string("boolean")])]),
                ],
                outputSchema: [:],
                riskTier: .write,
                idempotent: true
            ),
            CommandSpec(
                name: "lifecycle.quit",
                description: "Gracefully stop OwO Speak.",
                inputSchema: [
                    "type": .string("object"),
                    "additionalProperties": .bool(false),
                    "properties": .object([:]),
                ],
                outputSchema: [
                    "type": .string("object"),
                    "required": .array([.string("quitting")]),
                    "additionalProperties": .bool(false),
                    "properties": .object(["quitting": .object(["type": .string("boolean")])]),
                ],
                riskTier: .write,
                idempotent: true
            ),
        ]

        let events: [EventSpec] = [
            EventSpec(topic: "speak.state.changed", description: "Emitted when OwO Speak transitions between Idle, Listening, Transcribing, Done, and Error."),
            EventSpec(topic: "speak.audio.muted", description: "Emitted when Listening hard-mute activates or releases across Mux and Hardware."),
        ]

        let surfaces: [SurfaceSpec] = [
            SurfaceSpec(
                surface: "speak",
                title: "OwO Speak",
                description: "Floating Apple Silicon dictation overlay pill with pluggable SpeakSkin.",
                supportsCapture: true,
                supportsInject: true
            ),
            SurfaceSpec(
                surface: "speak-panel",
                title: "OwO Speak Studio",
                description: "Minimal pinnable Studio Window for Dictations, Meetings, Snippets, and Settings.",
                supportsCapture: true,
                supportsInject: false
            ),
        ]

        let macroLayers: [MacroLayerSpec] = [
            MacroLayerSpec(
                layerId: "speak.listening",
                whenState: MacroLayerTrigger(serviceId: "speak", key: "speak.status", summaryState: .working),
                ttlMs: SpeakConstants.maxOverlayTTLMs
            ),
        ]

        return AbilityManifest(
            commands: commands,
            events: events,
            surfaces: surfaces,
            macroLayers: macroLayers
        )
    }

    // MARK: - Dictation Lifecycle

    public func startDictation(
        activeTarget: String? = nil,
        language: String = "en",
        context: CallContext? = nil
    ) throws -> ActiveOverlayLease {
        lifecycleLock.lock()
        defer { lifecycleLock.unlock() }
        return try startCaptureSessionLocked(
            title: "OwO Speak Dictation",
            activeTarget: activeTarget,
            language: language,
            meeting: nil,
            context: context
        )
    }

    public func stopDictation(overrideText: String? = nil) throws -> SpeakRecord {
        lifecycleLock.lock()
        defer { lifecycleLock.unlock() }
        let (isListening, hasMeeting) = stateLock.withLock { (state.isListening, activeMeeting != nil) }
        guard isListening else {
            throw OwoCtlError.invalidParams("cannot stop dictation when not in listening state")
        }
        guard !hasMeeting else {
            throw OwoCtlError.invalidParams("cannot stop dictation while a meeting session is active; use speak.meeting_stop")
        }
        return try finishCaptureSessionLocked(
            kind: .dictation,
            recordIDPrefix: "dict",
            explicitID: nil,
            explicitTarget: nil,
            exitReason: "dictation.stop",
            overrideText: overrideText,
            inserted: true
        )
    }

    public func cancelDictation() {
        lifecycleLock.lock()
        defer { lifecycleLock.unlock() }
        oledDrawer.fence()
        let session: StreamingASRSession? = stateLock.withLock {
            let active = activeStreamingSession
            activeStreamingSession = nil
            listeningStartedAtMs = nil
            listeningTarget = nil
            activeMeeting = nil
            return active
        }
        session?.cancel()
        audioSource.discardCapture()
        hardMute.exitListening(reason: "dictation.cancel")
        publishRmsSilence()
        transition(to: .idle)
    }

    /// Transitions `.done` back to `.idle` if still in `.done` (safe no-op if a new session started).
    @discardableResult
    public func resetDoneToIdleIfNeeded() -> Bool {
        lifecycleLock.lock()
        defer { lifecycleLock.unlock() }
        let isDone = stateLock.withLock {
            if case .done = state { return true }
            return false
        }
        guard isDone else { return false }
        transition(to: .idle)
        return true
    }

    /// Transitions `.error` back to `.idle` if still in `.error` (safe no-op if a new session started).
    @discardableResult
    public func resetErrorToIdleIfNeeded() -> Bool {
        lifecycleLock.lock()
        defer { lifecycleLock.unlock() }
        let isError = stateLock.withLock {
            if case .error = state { return true }
            return false
        }
        guard isError else { return false }
        transition(to: .idle)
        return true
    }

    /// Surfaces a typed user-facing error state (e.g. missing permissions) without altering active leases.
    public func surfaceError(code: SpeakErrorCode, plainMessage: String) {
        lifecycleLock.lock()
        defer { lifecycleLock.unlock() }
        guard !stateLock.withLock({ state.isListening }) else { return }
        transition(to: .error(code: code, plainMessage: plainMessage))
    }

    /// Evicts idle CoreAudio and ASR resources when no capture, transcription, or meeting is active.
    @discardableResult
    public func evictIdleResources() -> Bool {
        let isIdle: Bool = stateLock.withLock {
            switch state {
            case .idle, .done, .error:
                return activeStreamingSession == nil && activeMeeting == nil
            case .listening, .transcribing:
                return false
            }
        }
        guard isIdle else { return false }
        audioSource.evictIdle()
        asrEngine.evictIdle()
        return true
    }

    /// Outcome returned by an atomic dictation toggle (`speak.dictation_toggle`).
    public enum DictationToggleOutcome: Sendable, Equatable {
        case started(ActiveOverlayLease)
        case stopped(SpeakRecord)
    }

    /// Atomically starts dictation if idle/non-listening, or stops and transcribes if currently listening.
    public func toggleDictation(activeTarget: String? = nil) throws {
        _ = try toggleDictationWithOutcome(activeTarget: activeTarget)
    }

    /// Atomically toggles dictation and returns whether it started a lease or stopped with a transcript record.
    /// `preflightStart`, when supplied, runs under `lifecycleLock` in the start branch only (preventing TOCTOU).
    public func toggleDictationWithOutcome(
        activeTarget: String? = nil,
        language: String = "en",
        overrideText: String? = nil,
        context: CallContext? = nil,
        preflightStart: (() throws -> Void)? = nil
    ) throws -> DictationToggleOutcome {
        lifecycleLock.lock()
        defer { lifecycleLock.unlock() }
        let (isListening, hasMeeting) = stateLock.withLock { (state.isListening, activeMeeting != nil) }
        if isListening {
            guard !hasMeeting else {
                throw OwoCtlError.invalidParams("cannot toggle dictation while a meeting session is active; use speak.meeting_stop")
            }
            let rec = try finishCaptureSessionLocked(
                kind: .dictation,
                recordIDPrefix: "dict",
                explicitID: nil,
                explicitTarget: nil,
                exitReason: "dictation.stop",
                overrideText: overrideText,
                inserted: true
            )
            return .stopped(rec)
        } else {
            try preflightStart?()
            let lease = try startCaptureSessionLocked(
                title: "OwO Speak Dictation",
                activeTarget: activeTarget,
                language: language,
                meeting: nil,
                context: context
            )
            return .started(lease)
        }
    }

    /// Updates elapsed Listening clock and renews Tier 3 OLED lease if approaching TTL.
    /// Fails closed (stops capture, releases mute, transitions to `.error`) if renewal fails.
    public func tick(context: CallContext? = nil) throws {
        lifecycleLock.lock()
        defer { lifecycleLock.unlock() }
        guard stateLock.withLock({ state.isListening }) else { return }

        do {
            _ = try hardMute.renewIfNeeded(context: context)
        } catch {
            oledDrawer.fence()
            let cancelledSession: StreamingASRSession? = stateLock.withLock {
                let active = activeStreamingSession
                activeStreamingSession = nil
                return active
            }
            cancelledSession?.cancel()
            let samples = audioSource.stopCapture()
            let sourceRate = audioSource.lastCapturedSampleRateHz
            publishRmsSilence()
            hardMute.exitListening(reason: "listening.lease_renew_failed")
            let (sampleRate, recordID): (Int, String) = stateLock.withLock {
                let resolvedRate = didReceiveFrameSampleRate
                    ? capturedSampleRateHz
                    : (sourceRate >= 8_000 ? sourceRate : capturedSampleRateHz)
                let id = activeMeeting?.id ?? "dict-\(wallClockMs())-\(UUID().uuidString.prefix(8).lowercased())"
                listeningStartedAtMs = nil
                activeMeeting = nil
                return (resolvedRate, id)
            }
            writeRecoveryWavBestEffort(
                recordID: recordID,
                samples: samples,
                sampleRateHz: sampleRate,
                reason: "lease_renew_failed"
            )
            transition(to: .error(code: .overlayLeaseInvalid, plainMessage: "Overlay lease interrupted; audio saved for recovery."))
            throw error
        }

        let updated = stateLock.withLock { () -> (SpeakState, UInt64, (@Sendable (SpeakState) -> Void)?)? in
            guard case .listening(let bands, _, let target) = state, let start = listeningStartedAtMs else {
                return nil
            }
            let now = clock.nowMs()
            let elapsed = now >= start ? (now - start) : 0
            let next = SpeakState.listening(rmsBands: bands, elapsedMs: elapsed, activeTarget: target)
            state = next
            stateSequence &+= 1
            return (next, activeOledGeneration, _onStateChange)
        }
        if let updated {
            // Keep StateTable free of periodic tick JSON churn; notify local UI & coalesced OLED drawer only.
            updated.2?(updated.0)
            maybeDrawActiveOverlay(state: updated.0, force: false, generation: updated.1)
        }
    }

    // MARK: - Meeting Lifecycle

    public func startMeeting(
        title: String = "Local Meeting",
        language: String = "en",
        promoteFromDictation: Bool = false,
        context: CallContext? = nil
    ) throws -> MeetingSession {
        lifecycleLock.lock()
        defer { lifecycleLock.unlock() }
        let startedWallMs = wallClockMs()
        let session = MeetingSession(
            id: "mtg-\(startedWallMs)-\(UUID().uuidString.prefix(8).lowercased())",
            title: title,
            startedAtMs: startedWallMs
        )
        _ = try startCaptureSessionLocked(
            title: "OwO Speak Meeting",
            activeTarget: "meeting:\(title)",
            language: language,
            meeting: session,
            promoteFromDictation: promoteFromDictation,
            context: context
        )
        return session
    }

    public func stopMeeting(overrideText: String? = nil) throws -> SpeakRecord {
        lifecycleLock.lock()
        defer { lifecycleLock.unlock() }
        guard let session = stateLock.withLock({ activeMeeting }) else {
            throw OwoCtlError.invalidParams("no active meeting session")
        }
        return try finishCaptureSessionLocked(
            kind: .meeting,
            recordIDPrefix: "mtg",
            explicitID: session.id,
            explicitTarget: session.title,
            exitReason: "meeting.stop",
            overrideText: overrideText,
            inserted: false
        )
    }

    // MARK: - Service Call Router (accepts both canonical `speak.*` and `dictation.*`/`meeting.*` aliases)

    private func listPage<Item: Encodable>(
        _ items: [Item], key: String, offset: JSONValue?
    ) throws -> [String: JSONValue] {
        guard let start = (offset ?? .int(0)).uintValue.flatMap(Int.init(exactly:)) else {
            throw OwoCtlError.invalidParams("offset must be a nonnegative integer")
        }
        // Reserve room for the wire envelope, result key and continuation.
        var remaining = MAX_FRAME_BYTES - 1024
        var page: [JSONValue] = []
        for item in items.dropFirst(start) {
            let value = JSONValue.object(try encodeToJSONObject(item))
            let size = try value.encodeUTF8().count + 1
            if size > remaining {
                guard !page.isEmpty else {
                    throw OwoCtlError.invalidParams("individual vault item exceeds the Control frame limit")
                }
                return [key: .array(page), "next_offset": .int(Int64(start + page.count))]
            }
            page.append(value)
            remaining -= size
        }
        return [key: .array(page)]
    }

    public func handleServiceCall(
        command: String,
        arguments: [String: JSONValue],
        context: CallContext? = nil
    ) throws -> [String: JSONValue] {
        switch command {
        case "speak.dictation_start", "dictation.start":
            let lease = try startDictation(
                activeTarget: arguments["active_target"]?.stringValue,
                language: arguments["language"]?.stringValue ?? "en",
                context: context
            )
            return [
                "state": .string(currentState.kindName),
                "lease_id": .string(lease.leaseId),
                "ttl_ms": .uint(lease.ttlMs),
                "audio_policy": .string(lease.audioPolicy),
            ]
        case "speak.dictation_stop", "dictation.stop":
            let rec = try stopDictation(overrideText: arguments["override_text"]?.stringValue)
            return try encodeToJSONObject(rec)
        case "speak.dictation_cancel", "dictation.cancel":
            cancelDictation()
            return ["state": .string(currentState.kindName)]
        case "speak.dictation_toggle", "dictation.toggle":
            let outcome = try toggleDictationWithOutcome(
                activeTarget: arguments["active_target"]?.stringValue,
                language: arguments["language"]?.stringValue ?? "en",
                overrideText: arguments["override_text"]?.stringValue,
                context: context
            )
            switch outcome {
            case .started(let lease):
                return [
                    "toggled_to": .string("listening"),
                    "state": .string(currentState.kindName),
                    "lease_id": .string(lease.leaseId),
                    "ttl_ms": .uint(lease.ttlMs),
                    "audio_policy": .string(lease.audioPolicy),
                ]
            case .stopped(let rec):
                var payload = try encodeToJSONObject(rec)
                payload["toggled_to"] = .string("done")
                payload["state"] = .string(currentState.kindName)
                return payload
            }
        case "speak.dictation_list", "dictation.list":
            let recs = try vault.listRecords(kind: .dictation)
            return try listPage(recs, key: "records", offset: arguments["offset"])
        case "speak.dictation_read", "dictation.read":
            guard let id = arguments["id"]?.stringValue else {
                throw OwoCtlError.invalidParams("dictation.read requires string 'id'")
            }
            let rec = try vault.readRecord(id: id, kind: .dictation)
            return try encodeToJSONObject(rec)
        case "speak.dictation_write", "dictation.write":
            guard let id = arguments["id"]?.stringValue, let text = arguments["text"]?.stringValue else {
                throw OwoCtlError.invalidParams("dictation.write requires string 'id' and 'text'")
            }
            let rec = SpeakRecord(
                id: id,
                kind: .dictation,
                text: text,
                createdAtMs: wallClockMs(),
                durationMs: 0,
                language: arguments["language"]?.stringValue ?? "en"
            )
            try vault.writeRecord(rec)
            republishCurrentState()
            return try encodeToJSONObject(rec)
        case "speak.dictation_delete", "dictation.delete":
            guard let id = arguments["id"]?.stringValue else {
                throw OwoCtlError.invalidParams("dictation.delete requires string 'id'")
            }
            let deleted = try vault.deleteRecord(id: id, kind: .dictation)
            if deleted { republishCurrentState() }
            return ["deleted": .bool(deleted), "id": .string(id)]
        case "speak.meeting_start", "meeting.start":
            let promoteFromDictation: Bool
            if let rawPromote = arguments["promote_from_dictation"], rawPromote != .null {
                guard let parsed = rawPromote.boolValue else {
                    throw OwoCtlError.invalidParams("meeting.start 'promote_from_dictation' must be a boolean")
                }
                promoteFromDictation = parsed
            } else {
                promoteFromDictation = false
            }
            let session = try startMeeting(
                title: arguments["title"]?.stringValue ?? "Local Meeting",
                language: arguments["language"]?.stringValue ?? "en",
                promoteFromDictation: promoteFromDictation,
                context: context
            )
            return try encodeToJSONObject(session)
        case "speak.meeting_stop", "meeting.stop":
            let rec = try stopMeeting(overrideText: arguments["override_text"]?.stringValue)
            return try encodeToJSONObject(rec)
        case "speak.meeting_status", "meeting.status":
            let active = currentMeeting
            return [
                "active": .bool(active != nil),
                "meeting_id": active.map { .string($0.id) } ?? .null,
                "state": .string(currentState.kindName),
            ]
        case "speak.meeting_list", "meeting.list":
            let recs = try vault.listRecords(kind: .meeting)
            return try listPage(recs, key: "records", offset: arguments["offset"])
        case "speak.meeting_read", "meeting.read":
            guard let id = arguments["id"]?.stringValue else {
                throw OwoCtlError.invalidParams("meeting.read requires string 'id'")
            }
            let rec = try vault.readRecord(id: id, kind: .meeting)
            return try encodeToJSONObject(rec)
        case "speak.meeting_delete", "meeting.delete":
            guard let id = arguments["id"]?.stringValue else {
                throw OwoCtlError.invalidParams("meeting.delete requires string 'id'")
            }
            let deleted = try vault.deleteRecord(id: id, kind: .meeting)
            if deleted { republishCurrentState() }
            return ["deleted": .bool(deleted), "id": .string(id)]
        case "speak.snippet_list", "snippet.list":
            let snippets = try vault.listSnippets()
            return try listPage(snippets, key: "snippets", offset: arguments["offset"])
        case "speak.snippet_read", "snippet.read":
            guard let id = arguments["id"]?.stringValue else {
                throw OwoCtlError.invalidParams("snippet.read requires string 'id'")
            }
            let snippet = try vault.readSnippet(id: id)
            return try encodeToJSONObject(snippet)
        case "speak.snippet_upsert", "snippet.upsert":
            guard let trigger = arguments["trigger"]?.stringValue,
                  !trigger.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                  let expansion = arguments["expansion"]?.stringValue
            else {
                throw OwoCtlError.invalidParams("snippet.upsert requires non-empty string 'trigger' and string 'expansion'")
            }
            let nowMs = Int64(wallClockMs())
            let id: String
            if let explicit = arguments["id"]?.stringValue, !explicit.isEmpty {
                id = explicit
            } else if let key = context?.idempotencyKey, !key.isEmpty {
                id = "snip-\(key)"
            } else {
                id = "snip-\(nowMs)-\(UUID().uuidString.prefix(8).lowercased())"
            }
            let enabled: Bool
            if let rawEnabled = arguments["enabled"], rawEnabled != .null {
                guard let boolVal = rawEnabled.boolValue else {
                    throw OwoCtlError.invalidParams("snippet.upsert 'enabled' must be a boolean")
                }
                enabled = boolVal
            } else {
                enabled = true
            }
            let existingCreatedAtMs: Int64?
            do {
                existingCreatedAtMs = try vault.readSnippet(id: id).created_at_ms
            } catch OwoeVaultError.recordNotFound {
                existingCreatedAtMs = nil
            }
            let snippet = SpeakSnippetRecord(
                id: id,
                trigger: trigger,
                expansion: expansion,
                enabled: enabled,
                created_at_ms: existingCreatedAtMs ?? nowMs,
                updated_at_ms: nowMs
            )
            try vault.upsertSnippet(snippet)
            republishCurrentState()
            return try encodeToJSONObject(snippet)
        case "speak.snippet_delete", "snippet.delete":
            guard let id = arguments["id"]?.stringValue else {
                throw OwoCtlError.invalidParams("snippet.delete requires string 'id'")
            }
            let deleted = try vault.deleteSnippet(id: id)
            if deleted { republishCurrentState() }
            return ["deleted": .bool(deleted), "id": .string(id)]
        case "speak.status":
            let muteSnap = hardMute.snapshot
            return [
                "state": .string(currentState.kindName),
                "encrypt": .bool(vault.isEncryptionEnabled),
                "camera_overlay": .bool(isCameraOverlayEnabled),
                "hard_muted": .bool(muteSnap.isMuted),
                "overlay_lease_id": muteSnap.activeLease.map { .string($0.leaseId) } ?? .null,
                "active_meeting_id": currentMeeting.map { .string($0.id) } ?? .null,
                "dictation_count": .int(Int64(vault.countRecords(kind: .dictation))),
                "meeting_count": .int(Int64(vault.countRecords(kind: .meeting))),
                "snippet_count": .int(Int64(vault.countSnippets())),
            ]
        default:
            throw OwoCtlError.invalidParams("unsupported command '\(command)'")
        }
    }

    // MARK: - Private Serialized Helpers

    private func startCaptureSessionLocked(
        title: String,
        activeTarget: String?,
        language: String,
        meeting: MeetingSession?,
        promoteFromDictation: Bool = false,
        context: CallContext?
    ) throws -> ActiveOverlayLease {
        // Commit-time active-session guard: never silently cancel an active streaming session or overwrite an active meeting.
        let (existingState, existingMeeting) = stateLock.withLock { (state, activeMeeting) }
        if existingState.isListening {
            if let meeting, promoteFromDictation, existingMeeting == nil {
                // Explicit triple-Fn speculative-dictation -> meeting promotion: keep audio capture and hard-mute continuous.
                guard let activeLease = hardMute.snapshot.activeLease else {
                    throw HardMuteError.leaseAcquisitionFailed("no active overlay lease during dictation promotion")
                }
                let drawGen = oledDrawer.beginSession()
                let promotedState: SpeakState = stateLock.withLock {
                    activeMeeting = meeting
                    listeningTarget = activeTarget
                    listeningLanguage = language
                    activeOledGeneration = drawGen
                    if case .listening(let bands, let elapsedMs, _) = state {
                        return .listening(rmsBands: bands, elapsedMs: elapsedMs, activeTarget: activeTarget)
                    }
                    return .listening(rmsBands: [Float](repeating: 0.0, count: 8), elapsedMs: 0, activeTarget: activeTarget)
                }
                transition(to: promotedState)
                maybeDrawActiveOverlay(state: promotedState, force: true, generation: drawGen)
                return activeLease
            }
            if existingMeeting != nil {
                throw OwoCtlError.invalidParams("a meeting session is already active; stop or cancel it before starting a new session")
            }
            throw OwoCtlError.invalidParams("a dictation session is already active; stop or cancel it before starting a new session")
        }

        let startMs = clock.nowMs()
        let preStartRate = audioSource.lastCapturedSampleRateHz
        let streamingSession = StreamingASRSession(
            asrEngine: asrEngine,
            language: language,
            chunkerConfig: streamingChunkerConfig,
            initialSampleRateHz: preStartRate >= 8_000 ? preStartRate : 16_000
        )
        stateLock.withLock {
            activeStreamingSession = streamingSession
        }

        // Overlap audio capture startup on `startupQueue` with Tier 3 OLED overlay lease + hard-mute
        // acquisition on the caller thread so sequenced `state.publish` stays on the serve thread
        // (zero deadlock over `owod.sock`) while leading speech is buffered immediately.
        let group = DispatchGroup()
        let captureBox = LockedResultBox<Void>()
        let sourceRef = audioSource
        group.enter()
        startupQueue.async { [weak self] in
            captureBox.set(Result {
                try sourceRef.startCapture { [weak self] frame in
                    self?.onAudioFrame(frame, session: streamingSession)
                }
            })
            group.leave()
        }

        let hardMuteResult = Result {
            try hardMute.enterListening(title: title, activeTarget: activeTarget, context: context)
        }
        group.wait()

        let captureResult = captureBox.get()
            ?? .failure(AudioCaptureError.noInputDevice)

        let lease: ActiveOverlayLease
        switch (hardMuteResult, captureResult) {
        case (.success(let acquiredLease), .success):
            lease = acquiredLease
        case (.failure(let hardMuteError), _):
            // Fail closed: hard-mute failed; cancel background ASR and discard any capture started during overlap.
            streamingSession.cancel()
            if case .success = captureResult {
                audioSource.discardCapture()
            }
            publishRmsSilence()
            stateLock.withLock {
                if activeStreamingSession === streamingSession {
                    activeStreamingSession = nil
                }
                listeningStartedAtMs = nil
                listeningTarget = nil
                activeMeeting = nil
            }
            transition(to: .error(code: .hardMuteUnavailable, plainMessage: String(describing: hardMuteError)))
            throw hardMuteError
        case (.success, .failure(let captureError)):
            streamingSession.cancel()
            hardMute.exitListening(reason: "capture_start_failed")
            publishRmsSilence()
            stateLock.withLock {
                if activeStreamingSession === streamingSession {
                    activeStreamingSession = nil
                }
                listeningStartedAtMs = nil
                listeningTarget = nil
                activeMeeting = nil
            }
            transition(to: .error(code: .audioCaptureFailed, plainMessage: "Audio capture failed: \(captureError)"))
            throw captureError
        }

        let initialRate = audioSource.lastCapturedSampleRateHz
        let drawGen = oledDrawer.beginSession()
        stateLock.withLock {
            listeningStartedAtMs = startMs
            listeningTarget = activeTarget
            listeningLanguage = language
            capturedSampleRateHz = initialRate >= 8_000 ? initialRate : 16_000
            didReceiveFrameSampleRate = false
            activeMeeting = meeting
            lastOledDrawMs = 0
            activeOledGeneration = drawGen
        }
        let listeningState = SpeakState.listening(rmsBands: [Float](repeating: 0.0, count: 8), elapsedMs: 0, activeTarget: activeTarget)
        transition(to: listeningState)
        maybeDrawActiveOverlay(state: listeningState, force: true, generation: drawGen)
        return lease
    }

    private func finishCaptureSessionLocked(
        kind: SpeakRecord.Kind,
        recordIDPrefix: String,
        explicitID: String?,
        explicitTarget: String?,
        exitReason: String,
        overrideText: String?,
        inserted: Bool
    ) throws -> SpeakRecord {
        // Fence OLED draws and switch local state to `.transcribing` immediately so the floating pill
        // responds before `stopCapture()` flush grace and synchronous `hw.lease_release` IPC run.
        oledDrawer.fence()
        let transcribingState = SpeakState.transcribing(progressHint: 0.5)
        let localStateChange = stateLock.withLock { () -> (@Sendable (SpeakState) -> Void)? in
            state = transcribingState
            stateSequence &+= 1
            if kind == .meeting { activeMeeting = nil }
            return _onStateChange
        }
        localStateChange?(transcribingState)

        let samples = audioSource.stopCapture()
        let captureStoppedMonoMs = clock.nowMs()
        let sourceSampleRate = audioSource.lastCapturedSampleRateHz
        publishRmsSilence()
        hardMute.exitListening(reason: exitReason)

        let (startMs, target, lang, sampleRate, streamingSession, meetingID) = stateLock.withLock { () -> (UInt64, String?, String, Int, StreamingASRSession?, String?) in
            let s = listeningStartedAtMs ?? captureStoppedMonoMs
            let t = explicitTarget ?? listeningTarget
            let l = listeningLanguage
            let resolvedRate = didReceiveFrameSampleRate
                ? capturedSampleRateHz
                : (sourceSampleRate >= 8_000 ? sourceSampleRate : capturedSampleRateHz)
            let session = activeStreamingSession
            activeStreamingSession = nil
            listeningStartedAtMs = nil
            return (s, t, l, resolvedRate, session, activeMeeting?.id)
        }

        // Capture accurate recording duration immediately upon stopCapture(), excluding ASR latency.
        let duration = captureStoppedMonoMs >= startMs ? (captureStoppedMonoMs - startMs) : 0
        let createdAtMs = wallClockMs()
        let recordID = explicitID ?? "\(recordIDPrefix)-\(createdAtMs)-\(UUID().uuidString.prefix(8).lowercased())"

        publishStateProjection(transcribingState, meetingID: meetingID)

        let rawTranscriptText: String
        let resolvedLang: String
        if let overrideText {
            streamingSession?.cancel()
            rawTranscriptText = overrideText
            resolvedLang = lang
        } else {
            do {
                let res: TranscriptionResult
                if let streamingSession {
                    res = try streamingSession.finish(
                        allCapturedSamples: samples,
                        sampleRateHz: sampleRate,
                        language: lang
                    )
                } else {
                    res = try asrEngine.transcribe(samples: samples, sampleRateHz: sampleRate, language: lang)
                }
                rawTranscriptText = res.text
                resolvedLang = res.language
            } catch {
                writeRecoveryWavBestEffort(recordID: recordID, samples: samples, sampleRateHz: sampleRate, reason: "asr_failed")
                if kind == .dictation { ShadowCapture.writeBestEffort(activeTarget: target, recordID: recordID, createdAtMs: createdAtMs, durationMs: duration, sampleRateHz: sampleRate, samples: samples, language: lang, rawText: nil, expandedText: nil, asrError: String(describing: error)) }
                transition(to: .error(code: .asrFailed, plainMessage: "ASR transcription failed: \(error)"))
                throw error
            }
        }

        let transcriptText: String
        if kind == .dictation, !rawTranscriptText.isEmpty {
            do {
                let snippets = try vault.listSnippets()
                let expanded = expandSnippets(in: rawTranscriptText, snippets: snippets)
                let ppConfig = stateLock.withLock { postProcessorConfig }
                transcriptText = TranscriptPostProcessor.process(expanded, config: ppConfig)
            } catch {
                writeRecoveryWavBestEffort(recordID: recordID, samples: samples, sampleRateHz: sampleRate, reason: "snippet_lookup_failed")
                transition(to: .error(code: .vaultFailed, plainMessage: "Snippet lookup failed: \(error)"))
                throw error
            }
        } else {
            transcriptText = rawTranscriptText
        }

        let record = SpeakRecord(
            id: recordID,
            kind: kind,
            text: transcriptText,
            createdAtMs: createdAtMs,
            durationMs: duration,
            language: resolvedLang,
            activeTarget: target
        )
        do {
            try vault.writeRecord(record)
        } catch {
            writeRecoveryWavBestEffort(recordID: recordID, samples: samples, sampleRateHz: sampleRate, reason: "vault_write_failed")
            transition(to: .error(code: .vaultFailed, plainMessage: "Vault write failed: \(error)"))
            throw error
        }
        if kind == .dictation { ShadowCapture.writeBestEffort(activeTarget: target, recordID: recordID, createdAtMs: createdAtMs, durationMs: duration, sampleRateHz: sampleRate, samples: samples, language: resolvedLang, rawText: rawTranscriptText, expandedText: transcriptText, asrError: nil) }

        if overrideText == nil,
           Self.shouldWriteRecoveryWavForTranscript(
               transcript: rawTranscriptText,
               durationMs: duration,
               samples: samples,
               sampleRateHz: sampleRate
           ) {
            writeRecoveryWavBestEffort(recordID: recordID, samples: samples, sampleRateHz: sampleRate, reason: "suspicious_short_or_empty_transcript")
        }

        var wasInserted = inserted && !transcriptText.isEmpty
        if kind == .dictation, !transcriptText.isEmpty, let deliveryHook = stateLock.withLock({ _onDictationDelivered }) {
            wasInserted = deliveryHook(record)
        }
        transition(to: .done(charCount: transcriptText.count, inserted: wasInserted))
        return record
    }

    private func writeRecoveryWavBestEffort(
        recordID: String,
        samples: [Float],
        sampleRateHz: Int,
        reason: String
    ) {
        guard !samples.isEmpty else { return }
        do {
            let url = try vault.writeRecoveryWav(
                recordID: recordID,
                samples: samples,
                sampleRateHz: Double(sampleRateHz)
            )
            let msg = "[owo-speak] Saved recovery WAV (\(reason)) to \(url.path)\n"
            FileHandle.standardError.write(Data(msg.utf8))
        } catch {
            let msg = "[owo-speak] WARNING: Failed to write recovery WAV (\(reason)): \(error)\n"
            FileHandle.standardError.write(Data(msg.utf8))
        }
    }

    static func speechFrameRatio(
        samples: [Float],
        sampleRateHz: Int,
        frameDurationSec: Double = 0.1,
        rmsThreshold: Float = 0.015
    ) -> Double {
        guard !samples.isEmpty, sampleRateHz > 0 else { return 0.0 }
        let frameSize = max(1, Int((Double(sampleRateHz) * frameDurationSec).rounded()))
        var totalFrames = 0
        var speechFrames = 0
        var idx = 0
        while idx < samples.count {
            let end = min(samples.count, idx + frameSize)
            var sumSq: Float = 0.0
            for i in idx..<end {
                let raw = samples[i]
                let s = raw.isFinite ? raw : 0.0
                sumSq += s * s
            }
            let rms = sqrt(sumSq / Float(end - idx))
            if rms >= rmsThreshold {
                speechFrames += 1
            }
            totalFrames += 1
            idx = end
        }
        guard totalFrames > 0 else { return 0.0 }
        return Double(speechFrames) / Double(totalFrames)
    }

    static func shouldWriteRecoveryWavForTranscript(
        transcript: String,
        durationMs: UInt64,
        samples: [Float],
        sampleRateHz: Int
    ) -> Bool {
        guard durationMs >= 15_000, !samples.isEmpty else { return false }
        let vad = VoiceActivityDetector.analyze(samples: samples)
        guard vad.speechDetected else { return false }

        let trimmed = transcript.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty {
            return true
        }
        let wordCount = trimmed.split(whereSeparator: { $0.isWhitespace }).count
        let minExpectedWords = Int(Double(durationMs) / 1000.0 / 3.0)
        if wordCount < minExpectedWords {
            return speechFrameRatio(samples: samples, sampleRateHz: sampleRateHz) > 0.30
        }
        return false
    }

    private func onAudioFrame(_ frame: AudioFrame, session: StreamingASRSession) {
        // Feed every captured frame (including startup-overlap frames) into the session so `dispatchedSampleEnd`
        // remains sample-exact with `audioSource.stopCapture()`.
        session.ingest(frame: frame)

        // Atomically check and update only while still in `.listening` (prevents TOCTOU overwrite of `.transcribing`/`.done`/`.idle`).
        let updated = stateLock.withLock { () -> (SpeakState, UInt64, [RmsShmSlot], (@Sendable (SpeakState) -> Void)?)? in
            if frame.sampleRateHz >= 8_000, activeStreamingSession === session {
                capturedSampleRateHz = frame.sampleRateHz
                didReceiveFrameSampleRate = true
            }
            guard case .listening(_, _, let target) = state else { return nil }
            let start = listeningStartedAtMs ?? clock.nowMs()
            let now = clock.nowMs()
            let elapsed = now >= start ? (now - start) : 0
            let next = SpeakState.listening(
                rmsBands: SpeakState.normalizedBands(frame.rmsBands),
                elapsedMs: elapsed,
                activeTarget: target
            )
            state = next
            stateSequence &+= 1
            var slots: [RmsShmSlot] = []
            if let primary = rmsShmSlot { slots.append(primary) }
            if !attachedRmsStreams.isEmpty { slots.append(contentsOf: attachedRmsStreams.values) }
            return (next, activeOledGeneration, slots, _onStateChange)
        }
        if let updated {
            // Publish 32-band Float RMS strictly via `rms.f32x32.v1` shm seqlock (zero per-frame JSON StateTable RPCs).
            let flags: UInt32 = frame.speechDetected ? RmsShmSlot.speechDetectedFlag : 0
            for slot in updated.2 where slot.writable {
                _ = try? slot.writeBands(frame.rmsBands, flags: flags)
            }
            updated.3?(updated.0)
            maybeDrawActiveOverlay(state: updated.0, force: false, generation: updated.1)
        }
    }

    private func publishRmsSilence() {
        let slots: [RmsShmSlot] = stateLock.withLock {
            var out: [RmsShmSlot] = []
            if let primary = rmsShmSlot { out.append(primary) }
            if !attachedRmsStreams.isEmpty { out.append(contentsOf: attachedRmsStreams.values) }
            return out
        }
        for slot in slots where slot.writable {
            _ = try? slot.writeSilence()
        }
    }

    private func maybeDrawActiveOverlay(state nextState: SpeakState, force: Bool, generation: UInt64) {
        let now = clock.nowMs()
        let shouldDraw: Bool = stateLock.withLock {
            guard activeOledGeneration == generation else { return false }
            if force || lastOledDrawMs == 0 || now < lastOledDrawMs || (now - lastOledDrawMs) >= 33 {
                lastOledDrawMs = now
                return true
            }
            return false
        }
        if shouldDraw {
            oledDrawer.enqueue(nextState, generation: generation)
        }
    }

    private func transition(to nextState: SpeakState) {
        let meetingID = stateLock.withLock { () -> String? in
            state = nextState
            stateSequence &+= 1
            return activeMeeting?.id
        }
        publishStateUpdate(nextState, meetingID: meetingID, emitChange: true)
    }

    private func publishStateProjection(_ nextState: SpeakState, meetingID: String?) {
        publishStateUpdate(nextState, meetingID: meetingID, emitChange: false)
    }

    private func publishStateUpdate(
        _ nextState: SpeakState,
        meetingID: String?,
        emitChange: Bool
    ) {
        if let statePublisher {
            let params = StatePublishParams(
                serviceId: SpeakConstants.serviceID,
                key: "speak.status",
                summaryState: SummaryState(rawValue: nextState.summaryState),
                payload: nextState.toStatePayload(
                    activeMeetingId: meetingID,
                    dictationCount: vault.countRecords(kind: .dictation),
                    meetingCount: vault.countRecords(kind: .meeting),
                    snippetCount: vault.countSnippets()
                ),
                hostId: "local"
            )
            statePublisher(params)
        }
        if emitChange {
            let callback = stateLock.withLock { _onStateChange }
            callback?(nextState)
        }
    }
}

private final class LockedResultBox<Value>: @unchecked Sendable {
    private let lock = NSLock()
    private var result: Result<Value, Error>?

    func set(_ newValue: Result<Value, Error>) {
        lock.withLock { result = newValue }
    }

    func get() -> Result<Value, Error>? {
        lock.withLock { result }
    }
}

/// Latest-state-wins coalescing background drawer for `hw.draw` OLED telemetry.
///
/// Keeps a single pending slot so superseded frames drop cleanly and stop/cancel fencing
/// skips stale frames without ever blocking `deliveryQueue` or `SpeakController.lifecycleLock`.
private final class OledOverlayDrawer: @unchecked Sendable {
    private let lock = NSLock()
    private let queue = DispatchQueue(label: "dev.owo-workshop.owo-speak.oled-draw", qos: .utility)
    private let hardMute: HardMuteCoordinator
    private var generation: UInt64 = 0
    private var pendingState: SpeakState?
    private var isScheduled = false

    init(hardMute: HardMuteCoordinator) {
        self.hardMute = hardMute
    }

    func beginSession() -> UInt64 {
        lock.withLock {
            generation &+= 1
            pendingState = nil
            return generation
        }
    }

    func fence() {
        lock.withLock {
            generation &+= 1
            pendingState = nil
        }
    }

    func enqueue(_ state: SpeakState, generation expectedGen: UInt64) {
        let shouldSchedule: Bool = lock.withLock {
            guard generation == expectedGen else { return false }
            pendingState = state
            if isScheduled { return false }
            isScheduled = true
            return true
        }
        guard shouldSchedule else { return }
        queue.async { [weak self] in
            self?.drainLoop()
        }
    }

    func drain() {
        queue.sync {}
    }

    private func drainLoop() {
        while true {
            let next: SpeakState? = lock.withLock {
                guard let state = pendingState else {
                    isScheduled = false
                    return nil
                }
                pendingState = nil
                return state
            }
            guard let state = next else { return }
            hardMute.drawOverlay(for: state)
        }
    }
}
