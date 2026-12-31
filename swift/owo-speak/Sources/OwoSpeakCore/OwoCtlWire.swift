import Foundation
@_exported import OwoCtlSwift
@_exported import OwoKit

/// Speak-specific service identity and bounds (protocol constants live directly in `OwoCtlSwift`).
public enum SpeakConstants {
    /// Canonical OwO registry service identifier for Speak (`"speak"`).
    public static let serviceID = "speak"
    /// Fallback semantic version when running outside an app bundle (`"2.0.0"`).
    public static let version = "2.0.0"
    /// Charter §6 upper bound on Tier 3 OLED overlay lease TTL (`60_000` ms).
    public static let maxOverlayTTLMs: UInt64 = 60_000
    /// Default Tier 3 OLED overlay lease TTL (`30_000` ms).
    public static let defaultOverlayTTLMs: UInt64 = 30_000
    /// Maximum allowed offscreen capture width or height in logical pixels (`8_192`).
    public static let maxCapturePixelDimension = 8_192
    /// Maximum total rendered capture area (`16_777_216` px = 4096×4096) to prevent OOM.
    public static let maxCaptureTotalPixels = 16_777_216

    /// Resolves the live runtime version from `Bundle.main` (`CFBundleShortVersionString`),
    /// falling back to `version` for bare SwiftPM CLI/test runs.
    public static var runtimeVersion: String {
        resolveRuntimeVersion(bundle: .main)
    }

    /// Resolves `CFBundleShortVersionString` from `bundle`, falling back to `version`.
    public static func resolveRuntimeVersion(bundle: Bundle = .main) -> String {
        if let raw = bundle.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String {
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty {
                return trimmed
            }
        }
        return version
    }
}

// MARK: - OwoCtlSwift Speak Helpers

public extension AbilityManifest {
    /// Validates `AbilityManifest` via `OwoCtlSwift` and enforces the `"\(serviceID)."` command namespace prefix
    /// (allowing canonical `lifecycle.*` and `update.*` control-plane verbs).
    func validate(forServiceID serviceID: String) throws {
        try validate()
        let requiredPrefix = "\(serviceID)."
        for cmd in commands where !cmd.name.hasPrefix(requiredPrefix)
            && !cmd.name.hasPrefix("lifecycle.")
            && !cmd.name.hasPrefix("update.")
        {
            throw OwoCtlError.invalidParams(
                "command '\(cmd.name)' must start with '\(requiredPrefix)', 'lifecycle.', or 'update.' for service '\(serviceID)'"
            )
        }
    }
}

public extension HelloParams {
    static func speakDefault(
        instanceId: String = "speak-\(UUID().uuidString.prefix(8).lowercased())",
        pid: UInt32 = UInt32(max(1, ProcessInfo.processInfo.processIdentifier))
    ) -> HelloParams {
        HelloParams(
            protocolName: PROTOCOL_NAME,
            protocolVersion: .v2_0_0,
            minProtocolVersion: .v2_0_0,
            specVersion: "2.0.0",
            maxFrameBytes: UInt32(MAX_FRAME_BYTES),
            role: .product,
            client: ClientIdentity(
                serviceId: SpeakConstants.serviceID,
                version: SpeakConstants.runtimeVersion,
                pid: pid,
                instanceId: instanceId
            ),
            capabilities: ["commands", "state", "events", "streams"],
            features: [
                FEATURE_INBAND_STREAMS,
                FEATURE_RPC_CANCEL,
                FEATURE_CALLER_IDENTITY,
                FEATURE_SCM_RIGHTS,
            ],
            requiredFeatures: []
        )
    }
}

public extension RegisterParams {
    static func speakDefault(
        abilities: AbilityManifest,
        pid: UInt32 = UInt32(max(1, ProcessInfo.processInfo.processIdentifier))
    ) -> RegisterParams {
        RegisterParams(
            serviceId: SpeakConstants.serviceID,
            version: SpeakConstants.runtimeVersion,
            pid: pid,
            hostId: "local",
            capabilities: ["commands", "state", "events", "streams"],
            abilities: abilities
        )
    }
}

// MARK: - Speak-Specific Control-Plane DTOs (Not Present in OwoCtlSwift)

/// Propagation metadata carried across nested `service.call` invocations (`CHARTER.md` §3, §6).
public struct CallContext: Sendable, Equatable {
    public let callStack: [String]
    public let deadlineUnixMs: UInt64?
    public let idempotencyKey: String?

    public init(callStack: [String] = [], deadlineUnixMs: UInt64? = nil, idempotencyKey: String? = nil) {
        self.callStack = callStack
        self.deadlineUnixMs = deadlineUnixMs
        self.idempotencyKey = idempotencyKey
    }
}

/// Negotiable `stream.open` transport modes matching `owo-ctl/src/stream.rs`.
public enum SpeakStreamTransport: String, Sendable, Equatable, Codable {
    case fd
    case shm
    case inband
}

/// `stream.open` request parameters (accepting both `owod` `transports`/`purpose` and direct `kind`/`format`).
public struct SpeakStreamOpenParams: Sendable, Equatable {
    public let serviceId: String
    public let purpose: String
    public let format: String
    public let transports: [SpeakStreamTransport]
    public let fdKind: StreamFdKind?
    public let maxBytes: UInt64?
    public let hostId: String?

    public init(
        serviceId: String = SpeakConstants.serviceID,
        purpose: String = RmsShmSlot.format,
        format: String = RmsShmSlot.format,
        transports: [SpeakStreamTransport] = [.shm],
        fdKind: StreamFdKind? = .shm,
        maxBytes: UInt64? = UInt64(RmsShmSlot.totalBytes),
        hostId: String? = nil
    ) {
        self.serviceId = serviceId
        self.purpose = purpose
        self.format = format
        self.transports = transports
        self.fdKind = fdKind
        self.maxBytes = maxBytes
        self.hostId = hostId
    }

    public static func parse(from params: [String: JSONValue]) throws -> SpeakStreamOpenParams {
        if params["unix_path"] != nil || params["direct_socket_path"] != nil {
            throw OwoCtlError.invalidParams("legacy side-socket keys (unix_path/direct_socket_path) are forbidden")
        }
        let serviceId = params["service_id"]?.stringValue ?? SpeakConstants.serviceID
        let format = params["format"]?.stringValue ?? params["purpose"]?.stringValue ?? RmsShmSlot.format
        let purpose = params["purpose"]?.stringValue ?? format

        var parsedTransports: [SpeakStreamTransport] = []
        if let rawKind = params["kind"]?.stringValue {
            guard let t = SpeakStreamTransport(rawValue: rawKind) else {
                throw OwoCtlError.invalidParams("unsupported stream kind '\(rawKind)' (allowed: shm)")
            }
            parsedTransports = [t]
        } else if let arr = params["transports"]?.arrayValue {
            for item in arr {
                guard let s = item.stringValue, let t = SpeakStreamTransport(rawValue: s) else {
                    throw OwoCtlError.invalidParams("unsupported stream transport in transports[]")
                }
                if parsedTransports.contains(t) {
                    throw OwoCtlError.invalidParams("duplicate stream transport '\(s)'")
                }
                parsedTransports.append(t)
            }
        } else {
            parsedTransports = [.shm]
        }

        let fdKind: StreamFdKind?
        if let rawFdKind = params["fd_kind"]?.stringValue {
            guard let parsed = StreamFdKind(rawValue: rawFdKind) else {
                throw OwoCtlError.invalidParams("unsupported fd_kind '\(rawFdKind)'")
            }
            fdKind = parsed
        } else {
            fdKind = parsedTransports.contains(.shm) ? .shm : nil
        }

        let maxBytes = params["max_bytes"]?.uintValue
        let hostId = params["host_id"]?.stringValue
        let decoded = SpeakStreamOpenParams(
            serviceId: serviceId,
            purpose: purpose,
            format: format,
            transports: parsedTransports,
            fdKind: fdKind,
            maxBytes: maxBytes,
            hostId: hostId
        )
        try decoded.validate()
        return decoded
    }

    public func validate() throws {
        guard isValidServiceId(serviceId) else {
            throw OwoCtlError.invalidParams("invalid service_id '\(serviceId)'")
        }
        guard isValidStateKey(purpose) else {
            throw OwoCtlError.invalidParams("invalid stream purpose '\(purpose)'")
        }
        guard !transports.isEmpty, transports.count <= 3 else {
            throw OwoCtlError.invalidParams("stream.open transports length must be 1..=3")
        }
        try validateOptionalConcreteHostId(hostId)
        if let maxBytes, maxBytes == 0 || maxBytes > UInt64(RmsShmSlot.maxShmBytes) {
            throw OwoCtlError.invalidParams("stream.open max_bytes \(maxBytes) out of bounds")
        }
    }
}

/// `stream.open` result advertising the `rms.f32x32.v1` 4 KiB `shm` slot.
public struct SpeakStreamOpenResult: Sendable, Equatable, Codable {
    public let streamId: UInt32
    public let transport: SpeakStreamTransport
    public let kind: String
    public let fdKind: StreamFdKind
    public let format: String
    public let shmBytes: UInt64

    enum CodingKeys: String, CodingKey {
        case streamId = "stream_id"
        case transport
        case kind
        case fdKind = "fd_kind"
        case format
        case shmBytes = "shm_bytes"
    }

    public init(
        streamId: UInt32,
        transport: SpeakStreamTransport = .shm,
        kind: String = "shm",
        fdKind: StreamFdKind = .shm,
        format: String = RmsShmSlot.format,
        shmBytes: UInt64 = UInt64(RmsShmSlot.totalBytes)
    ) {
        self.streamId = streamId
        self.transport = transport
        self.kind = kind
        self.fdKind = fdKind
        self.format = format
        self.shmBytes = shmBytes
    }
}

// MARK: - Headless Render & Input Parity DTOs (`CHARTER.md` §9)

public struct LayoutRect: Sendable, Equatable, Codable {
    public let id: String
    public let x: Double
    public let y: Double
    public let width: Double
    public let height: Double
    public let kind: String?

    public init(id: String, x: Double, y: Double, width: Double, height: Double, kind: String? = nil) {
        self.id = id
        self.x = x
        self.y = y
        self.width = width
        self.height = height
        self.kind = kind
    }

    public func contains(x px: Double, y py: Double) -> Bool {
        px >= x && px <= (x + width) && py >= y && py <= (y + height)
    }

    public var centerX: Double { x + width / 2.0 }
    public var centerY: Double { y + height / 2.0 }
}

public struct CaptureRequest: Sendable, Equatable, Codable {
    public let surface: String?
    public let outPath: String?
    public let width: UInt32?
    public let height: UInt32?
    public let scale: Double?
    public let includeLayoutRects: Bool
    public let hostId: String?

    enum CodingKeys: String, CodingKey {
        case surface
        case outPath = "out_path"
        case width, height, scale
        case includeLayoutRects = "include_layout_rects"
        case includeLayoutAlias = "include_layout"
        case hostId = "host_id"
    }

    public init(
        surface: String? = "speak",
        outPath: String? = nil,
        width: UInt32? = nil,
        height: UInt32? = nil,
        scale: Double? = nil,
        includeLayoutRects: Bool = false,
        hostId: String? = nil
    ) {
        self.surface = surface
        self.outPath = outPath
        self.width = width
        self.height = height
        self.scale = scale
        self.includeLayoutRects = includeLayoutRects
        self.hostId = hostId
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        surface = try c.decodeIfPresent(String.self, forKey: .surface)
        outPath = try c.decodeIfPresent(String.self, forKey: .outPath)
        width = try c.decodeIfPresent(UInt32.self, forKey: .width)
        height = try c.decodeIfPresent(UInt32.self, forKey: .height)
        scale = try c.decodeIfPresent(Double.self, forKey: .scale)
        let primary = try c.decodeIfPresent(Bool.self, forKey: .includeLayoutRects)
        let alias = try c.decodeIfPresent(Bool.self, forKey: .includeLayoutAlias)
        includeLayoutRects = primary ?? alias ?? false
        hostId = try c.decodeIfPresent(String.self, forKey: .hostId)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encodeIfPresent(surface, forKey: .surface)
        try c.encodeIfPresent(outPath, forKey: .outPath)
        try c.encodeIfPresent(width, forKey: .width)
        try c.encodeIfPresent(height, forKey: .height)
        try c.encodeIfPresent(scale, forKey: .scale)
        if includeLayoutRects {
            try c.encode(includeLayoutRects, forKey: .includeLayoutRects)
        }
        try c.encodeIfPresent(hostId, forKey: .hostId)
    }

    public func validate(expectedSurface: String? = "speak") throws {
        let allowed: Set<String>? = expectedSurface.map { [$0] }
        try validate(allowedSurfaces: allowed, defaultWidth: 320, defaultHeight: 64)
    }

    public func validate(
        allowedSurfaces: Set<String>?,
        defaultWidth: UInt32 = 320,
        defaultHeight: UInt32 = 64
    ) throws {
        if let surface {
            guard isValidSurfaceId(surface) else {
                throw OwoCtlError.invalidParams("invalid surface id '\(surface)'")
            }
            if let allowedSurfaces, !allowedSurfaces.contains(surface) {
                let expectedList = allowedSurfaces.sorted().joined(separator: ", ")
                throw OwoCtlError.invalidParams("surface '\(surface)' does not match allowed surfaces [\(expectedList)]")
            }
        }
        if let outPath {
            try validateSafeFilePath(outPath)
        }
        let resolvedW = width ?? defaultWidth
        let resolvedH = height ?? defaultHeight
        let resolvedScale = scale ?? 2.0
        guard (1...UInt32(SpeakConstants.maxCapturePixelDimension)).contains(resolvedW) else {
            throw OwoCtlError.invalidParams("capture width \(resolvedW) outside 1..=\(SpeakConstants.maxCapturePixelDimension)")
        }
        guard (1...UInt32(SpeakConstants.maxCapturePixelDimension)).contains(resolvedH) else {
            throw OwoCtlError.invalidParams("capture height \(resolvedH) outside 1..=\(SpeakConstants.maxCapturePixelDimension)")
        }
        guard resolvedScale.isFinite, resolvedScale > 0.0, resolvedScale <= 8.0 else {
            throw OwoCtlError.invalidParams("capture scale \(resolvedScale) outside (0.0, 8.0]")
        }
        let pixelW = Int((Double(resolvedW) * resolvedScale).rounded())
        let pixelH = Int((Double(resolvedH) * resolvedScale).rounded())
        guard pixelW >= 1, pixelH >= 1,
              pixelW <= SpeakConstants.maxCapturePixelDimension,
              pixelH <= SpeakConstants.maxCapturePixelDimension,
              pixelW * pixelH <= SpeakConstants.maxCaptureTotalPixels
        else {
            throw OwoCtlError.invalidParams("capture pixel dimensions \(pixelW)x\(pixelH) exceed hard memory cap")
        }
        try validateOptionalConcreteHostId(hostId)
    }
}

public struct CaptureResult: Sendable, Equatable, Codable {
    public let pngPath: String
    public let width: UInt32
    public let height: UInt32
    public let scale: Double
    public let sha256: String
    public let skin: String
    public let displayMode: String
    public let chromeStyle: String?
    public let slotMode: String?
    public let colorScheme: String?
    public let renderMs: UInt64
    public let layoutRects: [LayoutRect]?

    enum CodingKeys: String, CodingKey {
        case pngPath = "png_path"
        case width, height, scale, sha256, skin
        case displayMode = "display_mode"
        case chromeStyle = "chrome_style"
        case slotMode = "slot_mode"
        case colorScheme = "color_scheme"
        case renderMs = "render_ms"
        case layoutRects = "layout_rects"
    }

    public init(
        pngPath: String,
        width: UInt32,
        height: UInt32,
        scale: Double,
        sha256: String,
        skin: String,
        displayMode: String,
        chromeStyle: String? = nil,
        slotMode: String? = nil,
        colorScheme: String? = nil,
        renderMs: UInt64,
        layoutRects: [LayoutRect]?
    ) {
        self.pngPath = pngPath
        self.width = width
        self.height = height
        self.scale = scale
        self.sha256 = sha256
        self.skin = skin
        self.displayMode = displayMode
        self.chromeStyle = chromeStyle
        self.slotMode = slotMode
        self.colorScheme = colorScheme
        self.renderMs = renderMs
        self.layoutRects = layoutRects
    }
}

/// Display-blind core configuration hydrated from `owod` `config.get` (`speak.*` non-visual keys)
/// and readable directly from `~/.owo/products/speak/lkg-config.json` by `OwoSpeakCore` / `owo-core-xpc`.
///
/// Write/save ownership stays exclusively on `SpeakRuntimeConfig` in `SpeakSkin` so saving core
/// fields can never drop `display.*` or `speak.native_minimal_only` keys from `lkg-config.json`.
public struct SpeakCoreConfig: Sendable, Equatable, Codable {
    public static let minOverlayTTLMs: UInt64 = 1_000
    public static let maxOverlayTTLMs: UInt64 = SpeakConstants.maxOverlayTTLMs
    public static let defaultPanelPosition = "bottom"
    public static let defaultAutoPaste = true
    public static let defaultLanguage = "en-US"
    public static let defaultCameraOverlay = false
    public static let defaultNormalizeContractions = false
    public static let defaultFilterDisfluencies = false
    public static let defaultConfig = SpeakCoreConfig()

    public static let knownCoreKeys: [(dotted: String, short: String)] = [
        ("speak.position", "position"),
        ("speak.encrypt", "encrypt"),
        ("speak.compute_units", "compute_units"),
        ("speak.overlay_ttl_ms", "overlay_ttl_ms"),
        ("speak.auto_paste", "auto_paste"),
        ("speak.language", "language"),
        ("speak.camera_overlay", "camera_overlay"),
        ("speak.normalize_contractions", "normalize_contractions"),
        ("speak.filter_disfluencies", "filter_disfluencies"),
    ]

    public let encrypt: Bool
    public let computeUnits: String
    public let overlayTTLMs: UInt64
    public let panelPosition: String
    public let autoPaste: Bool
    public let language: String
    public let cameraOverlay: Bool
    /// Opt-in spoken contraction normalization (`wanna` -> `want to`, `gonna` -> `going to`); defaults to `false`.
    public let normalizeContractions: Bool
    /// Opt-in deterministic disfluency filtering (fillers, immediate stutters, simple restarts); defaults to `false`.
    public let filterDisfluencies: Bool

    /// Derived post-processing configuration passed to `TranscriptPostProcessor.process`.
    public var postProcessorConfig: TranscriptPostProcessorConfig {
        TranscriptPostProcessorConfig(
            normalizeContractions: normalizeContractions,
            filterDisfluencies: filterDisfluencies
        )
    }

    public var computeMode: CoreMLANEASREngine.ComputeMode {
        CoreMLANEASREngine.ComputeMode(rawValue: computeUnits) ?? .cpuAndNeuralEngine
    }

    enum CodingKeys: String, CodingKey {
        case encrypt = "speak.encrypt"
        case computeUnits = "speak.compute_units"
        case overlayTTLMs = "speak.overlay_ttl_ms"
        case panelPosition = "speak.position"
        case autoPaste = "speak.auto_paste"
        case language = "speak.language"
        case cameraOverlay = "speak.camera_overlay"
        case normalizeContractions = "speak.normalize_contractions"
        case filterDisfluencies = "speak.filter_disfluencies"
    }

    public init(
        encrypt: Bool = false,
        computeUnits: String = CoreMLANEASREngine.ComputeMode.cpuAndNeuralEngine.rawValue,
        overlayTTLMs: UInt64 = SpeakConstants.defaultOverlayTTLMs,
        panelPosition: String = SpeakCoreConfig.defaultPanelPosition,
        autoPaste: Bool = SpeakCoreConfig.defaultAutoPaste,
        language: String = SpeakCoreConfig.defaultLanguage,
        cameraOverlay: Bool = SpeakCoreConfig.defaultCameraOverlay,
        normalizeContractions: Bool = SpeakCoreConfig.defaultNormalizeContractions,
        filterDisfluencies: Bool = SpeakCoreConfig.defaultFilterDisfluencies
    ) {
        self.encrypt = encrypt
        self.computeUnits = Self.normalizeComputeUnits(computeUnits)
        self.overlayTTLMs = Self.clampOverlayTTL(overlayTTLMs)
        self.panelPosition = Self.normalizePanelPosition(panelPosition)
        self.autoPaste = autoPaste
        self.language = Self.normalizeLanguage(language)
        self.cameraOverlay = cameraOverlay
        self.normalizeContractions = normalizeContractions
        self.filterDisfluencies = filterDisfluencies
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let rawEncrypt = try c.decodeIfPresent(Bool.self, forKey: .encrypt) ?? false
        let rawUnits = try c.decodeIfPresent(String.self, forKey: .computeUnits)
            ?? CoreMLANEASREngine.ComputeMode.cpuAndNeuralEngine.rawValue
        let rawTTL = try c.decodeIfPresent(UInt64.self, forKey: .overlayTTLMs) ?? SpeakConstants.defaultOverlayTTLMs
        let rawPosition = try c.decodeIfPresent(String.self, forKey: .panelPosition) ?? Self.defaultPanelPosition
        let rawAutoPaste = try c.decodeIfPresent(Bool.self, forKey: .autoPaste) ?? Self.defaultAutoPaste
        let rawLanguage = try c.decodeIfPresent(String.self, forKey: .language) ?? Self.defaultLanguage
        let rawCameraOverlay = try c.decodeIfPresent(Bool.self, forKey: .cameraOverlay) ?? Self.defaultCameraOverlay
        let rawNormalizeContractions = try c.decodeIfPresent(Bool.self, forKey: .normalizeContractions)
            ?? Self.defaultNormalizeContractions
        let rawFilterDisfluencies = try c.decodeIfPresent(Bool.self, forKey: .filterDisfluencies)
            ?? Self.defaultFilterDisfluencies
        self.init(
            encrypt: rawEncrypt,
            computeUnits: rawUnits,
            overlayTTLMs: rawTTL,
            panelPosition: rawPosition,
            autoPaste: rawAutoPaste,
            language: rawLanguage,
            cameraOverlay: rawCameraOverlay,
            normalizeContractions: rawNormalizeContractions,
            filterDisfluencies: rawFilterDisfluencies
        )
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(encrypt, forKey: .encrypt)
        try c.encode(computeUnits, forKey: .computeUnits)
        try c.encode(overlayTTLMs, forKey: .overlayTTLMs)
        try c.encode(panelPosition, forKey: .panelPosition)
        try c.encode(autoPaste, forKey: .autoPaste)
        try c.encode(language, forKey: .language)
        try c.encode(cameraOverlay, forKey: .cameraOverlay)
        try c.encode(normalizeContractions, forKey: .normalizeContractions)
        try c.encode(filterDisfluencies, forKey: .filterDisfluencies)
    }

    /// Parses core non-visual `speak.*` keys from `owod` `config.get` (flat or nested).
    public static func parse(
        fromConfigResult result: [String: JSONValue],
        defaults: SpeakCoreConfig = .defaultConfig
    ) -> SpeakCoreConfig {
        let root = result["config"]?.objectValue ?? result
        let nestedSpeak = root["speak"]?.objectValue

        func lookupSpeak(_ dottedKey: String, shortKey: String) -> JSONValue? {
            if let flat = root[dottedKey] { return flat }
            return nestedSpeak?[shortKey]
        }

        let encrypt = lookupSpeak("speak.encrypt", shortKey: "encrypt")?.boolValue ?? defaults.encrypt
        let computeUnits = lookupSpeak("speak.compute_units", shortKey: "compute_units")?.stringValue ?? defaults.computeUnits
        let overlayTTL = lookupSpeak("speak.overlay_ttl_ms", shortKey: "overlay_ttl_ms")?.uintValue ?? defaults.overlayTTLMs
        let panelPosition = lookupSpeak("speak.position", shortKey: "position")?.stringValue ?? defaults.panelPosition
        let autoPaste = lookupSpeak("speak.auto_paste", shortKey: "auto_paste")?.boolValue ?? defaults.autoPaste
        let language = lookupSpeak("speak.language", shortKey: "language")?.stringValue ?? defaults.language
        let cameraOverlay = lookupSpeak("speak.camera_overlay", shortKey: "camera_overlay")?.boolValue ?? defaults.cameraOverlay
        let normalizeContractions = lookupSpeak("speak.normalize_contractions", shortKey: "normalize_contractions")?.boolValue
            ?? defaults.normalizeContractions
        let filterDisfluencies = lookupSpeak("speak.filter_disfluencies", shortKey: "filter_disfluencies")?.boolValue
            ?? defaults.filterDisfluencies

        return SpeakCoreConfig(
            encrypt: encrypt,
            computeUnits: computeUnits,
            overlayTTLMs: overlayTTL,
            panelPosition: panelPosition,
            autoPaste: autoPaste,
            language: language,
            cameraOverlay: cameraOverlay,
            normalizeContractions: normalizeContractions,
            filterDisfluencies: filterDisfluencies
        )
    }

    public static func explicitCoreKeys(inConfigResult result: [String: JSONValue]) -> Set<String> {
        let root = result["config"]?.objectValue ?? result
        let nestedSpeak = root["speak"]?.objectValue
        var present = Set<String>()
        for (dotted, short) in knownCoreKeys {
            let val = root[dotted] ?? nestedSpeak?[short]
            if let val, val != .null {
                present.insert(dotted)
            }
        }
        return present
    }

    public func jsonValue(forCoreKey key: String) -> JSONValue? {
        switch key {
        case "speak.position": return .string(panelPosition)
        case "speak.encrypt": return .bool(encrypt)
        case "speak.compute_units": return .string(computeUnits)
        case "speak.overlay_ttl_ms": return .uint(overlayTTLMs)
        case "speak.auto_paste": return .bool(autoPaste)
        case "speak.language": return .string(language)
        case "speak.camera_overlay": return .bool(cameraOverlay)
        case "speak.normalize_contractions": return .bool(normalizeContractions)
        case "speak.filter_disfluencies": return .bool(filterDisfluencies)
        default: return nil
        }
    }

    public func updatingCoreSetting(key: String, value: JSONValue) throws -> SpeakCoreConfig {
        guard key.hasPrefix("speak.") else {
            throw OwoCtlError.invalidParams("role=product can only write speak.* settings; refused '\(key)'")
        }

        var nextEncrypt = encrypt
        var nextComputeUnits = computeUnits
        var nextOverlayTTL = overlayTTLMs
        var nextPanelPosition = panelPosition
        var nextAutoPaste = autoPaste
        var nextLanguage = language
        var nextCameraOverlay = cameraOverlay
        var nextNormalizeContractions = normalizeContractions
        var nextFilterDisfluencies = filterDisfluencies

        switch key {
        case "speak.position":
            guard let raw = value.stringValue else {
                throw OwoCtlError.invalidParams("speak.position requires a string value")
            }
            let lower = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            guard lower == "bottom" || lower == "top" else {
                throw OwoCtlError.invalidParams("unsupported speak.position '\(raw)'")
            }
            nextPanelPosition = lower
        case "speak.encrypt":
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("speak.encrypt requires a boolean value")
            }
            nextEncrypt = b
        case "speak.compute_units":
            guard let raw = value.stringValue, CoreMLANEASREngine.ComputeMode(rawValue: raw) != nil else {
                throw OwoCtlError.invalidParams("speak.compute_units requires 'cpuAndNeuralEngine' or 'cpuAndGPU'")
            }
            nextComputeUnits = raw
        case "speak.overlay_ttl_ms":
            guard let ttl = value.uintValue, (Self.minOverlayTTLMs...Self.maxOverlayTTLMs).contains(ttl) else {
                throw OwoCtlError.invalidParams("speak.overlay_ttl_ms must be \(Self.minOverlayTTLMs)...\(Self.maxOverlayTTLMs)")
            }
            nextOverlayTTL = ttl
        case "speak.auto_paste":
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("speak.auto_paste requires a boolean value")
            }
            nextAutoPaste = b
        case "speak.language":
            guard let raw = value.stringValue else {
                throw OwoCtlError.invalidParams("speak.language requires a string value")
            }
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            try validatePrintableField(trimmed, field: "speak.language", maxLen: 32)
            nextLanguage = trimmed
        case "speak.camera_overlay":
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("speak.camera_overlay requires a boolean value")
            }
            nextCameraOverlay = b
        case "speak.normalize_contractions":
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("speak.normalize_contractions requires a boolean value")
            }
            nextNormalizeContractions = b
        case "speak.filter_disfluencies":
            guard let b = value.boolValue else {
                throw OwoCtlError.invalidParams("speak.filter_disfluencies requires a boolean value")
            }
            nextFilterDisfluencies = b
        default:
            throw OwoCtlError.invalidParams("unsupported speak setting '\(key)'")
        }

        return SpeakCoreConfig(
            encrypt: nextEncrypt,
            computeUnits: nextComputeUnits,
            overlayTTLMs: nextOverlayTTL,
            panelPosition: nextPanelPosition,
            autoPaste: nextAutoPaste,
            language: nextLanguage,
            cameraOverlay: nextCameraOverlay,
            normalizeContractions: nextNormalizeContractions,
            filterDisfluencies: nextFilterDisfluencies
        )
    }

    public static func defaultLKGURL(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        SafePathPolicy.resolveOWOHome(environment: environment)
            .appendingPathComponent("products", isDirectory: true)
            .appendingPathComponent("speak", isDirectory: true)
            .appendingPathComponent("lkg-config.json", isDirectory: false)
    }

    /// Loads verified core LKG snapshot (`O_NOFOLLOW`, owner-only `0600`). Returns `nil` only on `ENOENT`.
    public static func loadLKG(from url: URL = defaultLKGURL()) throws -> SpeakCoreConfig? {
        let data: Data
        do {
            data = try SpeakVault.safeReadNoFollow(at: url, maxBytes: 64 * 1024, requirePrivateOwnerOnly: true)
        } catch OwoeVaultError.ioError(_, let code) where code == ENOENT {
            return nil
        }
        return try JSONDecoder().decode(SpeakCoreConfig.self, from: data)
    }

    private static func normalizeComputeUnits(_ raw: String) -> String {
        if let mode = CoreMLANEASREngine.ComputeMode(rawValue: raw) {
            return mode.rawValue
        }
        return CoreMLANEASREngine.ComputeMode.cpuAndNeuralEngine.rawValue
    }

    private static func clampOverlayTTL(_ raw: UInt64) -> UInt64 {
        min(max(raw, minOverlayTTLMs), maxOverlayTTLMs)
    }

    private static func normalizePanelPosition(_ raw: String) -> String {
        raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() == "top" ? "top" : defaultPanelPosition
    }

    private static func normalizeLanguage(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.utf8.count <= 32,
              !trimmed.utf8.contains(where: { $0 < 0x20 || $0 == 0x7F })
        else {
            return defaultLanguage
        }
        return trimmed
    }
}
