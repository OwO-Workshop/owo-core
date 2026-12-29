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

/// Tracks `(hub_epoch, last_seen_seq)` across notifications and reconnects, matching Rust `owo_ctl::SyncCursor`.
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

    public var needsResync: Bool {
        resyncRequired
    }

    /// Clears `resyncRequired` after completing a full snapshot resync.
    public mutating func clearResync() {
        resyncRequired = false
    }

    /// Marks the cursor as requiring a full snapshot resync.
    public mutating func markResyncRequired() {
        resyncRequired = true
    }

    /// Records the authoritative `(hub_epoch, seq)` returned by a full snapshot (`since_seq: nil`)
    /// and clears `resyncRequired`.
    public mutating func observeSnapshot(hubEpoch: UInt64?, seq: UInt64?) {
        if let ep = hubEpoch, ep > 0, self.hubEpoch != ep {
            self.hubEpoch = ep
            self.lastSeenSeq = nil
        }
        if let s = seq, s > 0 {
            if let prev = self.lastSeenSeq {
                self.lastSeenSeq = max(prev, s)
            } else {
                self.lastSeenSeq = s
            }
        }
        self.resyncRequired = false
    }

    /// Reconciles the cursor against a new `hello.hub_epoch` after reconnecting.
    @discardableResult
    public mutating func onReconnect(_ newHubEpoch: UInt64?) -> SyncStep {
        let validNew = newHubEpoch.flatMap { $0 > 0 ? $0 : nil }
        switch (self.hubEpoch, validNew) {
        case (let prev?, let next?) where prev == next:
            break
        case (nil, let next?) where self.lastSeenSeq == nil:
            self.hubEpoch = next
        default:
            self.hubEpoch = validNew
            self.lastSeenSeq = nil
            self.resyncRequired = true
            return .resyncRequired
        }
        return self.resyncRequired ? .resyncRequired : .accepted
    }

    /// Returns `lastSeenSeq` suitable for `since_seq` replay ONLY when `!resyncRequired` and
    /// `currentEpoch` matches this cursor's non-zero `hubEpoch`.
    public func sinceSeqForEpoch(_ currentEpoch: UInt64?) -> UInt64? {
        guard !resyncRequired else { return nil }
        guard let mine = hubEpoch, let cur = currentEpoch, cur > 0, mine == cur else {
            return nil
        }
        return lastSeenSeq
    }

    /// Evaluates an incoming notification against epoch/seq state and `*.lagged` / `resync_required`.
    /// Ignores `log.record` (whose `seq` is a SQLite log rowid rather than the shared hub bus sequence).
    @discardableResult
    public mutating func observeNotify(
        method: String,
        seq: UInt64?,
        params: [String: JSONValue]
    ) -> SyncStep {
        if method == "log.record" {
            return .accepted
        }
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
