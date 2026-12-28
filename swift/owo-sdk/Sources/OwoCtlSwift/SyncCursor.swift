import Foundation

/// Result of evaluating one inbound notification against [`SyncCursor`].
public enum SyncStep: Sendable, Equatable {
    /// Monotonic sequence accepted on the active `hub_epoch`.
    case accepted
    /// Duplicate, zero, or out-of-order sequence on the active epoch; safe to ignore.
    case stale
    /// Hub epoch changed, a `*.lagged` notification arrived, or `resync_required: true` was set.
    case resyncRequired
}

/// Tracks `(hub_epoch, last_seen_seq)` across notifications and reconnects.
public struct SyncCursor: Sendable, Equatable {
    public private(set) var hubEpoch: UInt64?
    public private(set) var lastSeenSeq: UInt64?
    public private(set) var resyncRequired: Bool

    public init() {
        self.hubEpoch = nil
        self.lastSeenSeq = nil
        self.resyncRequired = false
    }

    /// Initializes a cursor from the `hub_epoch` advertised in `HelloResult` (ignoring `0`).
    public static func fromHello(_ hubEpoch: UInt64?) -> SyncCursor {
        var cursor = SyncCursor()
        if let hubEpoch, hubEpoch > 0 {
            cursor.hubEpoch = hubEpoch
        }
        return cursor
    }

    /// Evaluates an incoming notification against epoch/seq state and `*.lagged` / `resync_required`.
    @discardableResult
    public mutating func observeNotify(
        method: String,
        seq: UInt64?,
        params: [String: JSONValue]
    ) -> SyncStep {
        let lagged = method.hasSuffix(".lagged")
            || params["resync_required"]?.boolValue == true
        if lagged {
            resyncRequired = true
            return .resyncRequired
        }

        if let evEpoch = params["hub_epoch"]?.uintValue {
            if evEpoch == 0 {
                return .stale
            }
            if let expected = hubEpoch, expected != evEpoch {
                hubEpoch = evEpoch
                lastSeenSeq = nil
                resyncRequired = true
                return .resyncRequired
            }
            if hubEpoch == nil {
                hubEpoch = evEpoch
            }
        }

        if resyncRequired {
            return .resyncRequired
        }

        if let seq {
            if seq == 0 {
                return .stale
            }
            if let last = lastSeenSeq, seq <= last {
                return .stale
            }
            lastSeenSeq = seq
        }

        return .accepted
    }
}
