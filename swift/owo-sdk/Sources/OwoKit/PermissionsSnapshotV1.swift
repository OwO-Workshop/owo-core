import Foundation
import OwoCtlSwift

/// Normalized macOS TCC / extension permission status matching OwO v2 `StateTable` `"permissions"` schema v1.
public enum PermissionStatusV1: String, Codable, Sendable, Equatable, Hashable {
    case granted
    case denied
    case notDetermined = "not_determined"
    case restricted
}

/// Single permission entry inside `StateTable` key `"permissions"` (`schema_version: 1`).
public struct PermissionItemV1: Codable, Sendable, Equatable, Hashable {
    public let id: String
    public let label: String
    public let required: Bool
    public let status: PermissionStatusV1
    public let canPrompt: Bool
    public let settingsUrl: String
    public let requiresRestart: Bool
    public let watching: Bool
    public let affects: [String]
    public let checkedAtUnixMs: UInt64
    public let extensionStatus: String?

    enum CodingKeys: String, CodingKey {
        case id
        case label
        case required
        case status
        case canPrompt = "can_prompt"
        case settingsUrl = "settings_url"
        case requiresRestart = "requires_restart"
        case watching
        case affects
        case checkedAtUnixMs = "checked_at_unix_ms"
        case extensionStatus = "extension_status"
    }

    public init(
        id: String,
        label: String,
        required: Bool,
        status: PermissionStatusV1,
        canPrompt: Bool,
        settingsUrl: String,
        requiresRestart: Bool,
        watching: Bool,
        affects: [String],
        checkedAtUnixMs: UInt64,
        extensionStatus: String? = nil
    ) {
        self.id = id
        self.label = label
        self.required = required
        self.status = status
        self.canPrompt = canPrompt
        self.settingsUrl = settingsUrl
        self.requiresRestart = requiresRestart
        self.watching = watching
        self.affects = affects
        self.checkedAtUnixMs = checkedAtUnixMs
        self.extensionStatus = extensionStatus
    }

    /// Structural equality ignoring volatile `checkedAtUnixMs` so unchanged snapshots do not spam `state.publish`.
    public func isEquivalentIgnoringTimestamp(to other: PermissionItemV1) -> Bool {
        id == other.id
            && label == other.label
            && required == other.required
            && status == other.status
            && canPrompt == other.canPrompt
            && settingsUrl == other.settingsUrl
            && requiresRestart == other.requiresRestart
            && watching == other.watching
            && affects == other.affects
            && extensionStatus == other.extensionStatus
    }
}

/// Unified `StateTable` `"permissions"` payload (`schema_version: 1`) shared by companion Swift daemons.
public struct PermissionsSnapshotV1: Codable, Sendable, Equatable {
    public static let stateKey = "permissions"
    public static let currentSchemaVersion = 1

    public let schemaVersion: Int
    public let serviceId: String
    public let guiCapable: Bool
    public let items: [PermissionItemV1]

    enum CodingKeys: String, CodingKey {
        case schemaVersion = "schema_version"
        case serviceId = "service_id"
        case guiCapable = "gui_capable"
        case items
    }

    public init(
        schemaVersion: Int = PermissionsSnapshotV1.currentSchemaVersion,
        serviceId: String,
        guiCapable: Bool,
        items: [PermissionItemV1]
    ) {
        self.schemaVersion = schemaVersion
        self.serviceId = serviceId
        self.guiCapable = guiCapable
        self.items = items
    }

    public func item(id: String) -> PermissionItemV1? {
        items.first { $0.id == id }
    }

    public var missingItems: [PermissionItemV1] {
        items.filter { $0.requiresRestart || ($0.required && $0.status != .granted) }
    }

    public var summaryState: SummaryState {
        let needsAttention = items.contains { item in
            item.requiresRestart || (item.required && item.status != .granted)
        }
        return needsAttention ? .alert : .idle
    }

    public func isEquivalentIgnoringTimestamps(to other: PermissionsSnapshotV1) -> Bool {
        guard schemaVersion == other.schemaVersion,
            serviceId == other.serviceId,
            guiCapable == other.guiCapable,
            items.count == other.items.count
        else {
            return false
        }
        return zip(items, other.items).allSatisfy { $0.isEquivalentIgnoringTimestamp(to: $1) }
    }

    /// Encodes the snapshot into a `[String: JSONValue]` dictionary suitable for `state.publish`.
    public func toStatePayload() throws -> [String: JSONValue] {
        try encodeToJSONObject(self)
    }
}
