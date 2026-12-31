import Foundation
import OwoCtlSwift

/// Canonical POSIX path policy shared by `InstanceLock`, `SafeFileStore`, and OwO daemons.
///
/// Darwin `/tmp` and `/var` root aliases are the only permitted ancestor symlinks.
/// `/etc`, user/project links, NUL/control bytes, URL schemes, and `..` traversal fail closed.
public enum SafePathPolicy {
    /// Darwin system root aliases that may be symlinks (`/tmp -> private/tmp`, `/var -> private/var`).
    public static let allowedDarwinRootAliases: Set<String> = OwoCtlSwift.ALLOWED_DARWIN_ROOT_ALIASES

    /// Resolves `$OWO_HOME` (default `$HOME/.owo`) without touching AppKit or the network.
    public static func resolveOWOHome(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> URL {
        if let explicit = environment["OWO_HOME"], !explicit.isEmpty {
            return URL(fileURLWithPath: explicit, isDirectory: true)
        }
        if let home = environment["HOME"], !home.isEmpty {
            return URL(fileURLWithPath: home, isDirectory: true).appendingPathComponent(".owo", isDirectory: true)
        }
        return FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent(".owo", isDirectory: true)
    }

    /// Rejects empty paths, NUL/control bytes, URL schemes, and `..` components.
    public static func validateSafePath(_ path: String) throws {
        try OwoCtlSwift.validateSafePath(path)
    }

    /// Ensures `dirPath` exists as a user-owned, non-symlink `0700` directory via `OwoCtlSwift.ensureSocketDir`.
    public static func ensureSecureDirectory(_ dirPath: String) throws {
        try validateSafePath(dirPath)
        let normalized = collapseRepeatedSlashes(dirPath)
        try refuseSymlinksOnAncestors(normalized, allowRootAliasesOnTerminal: false)
        try OwoCtlSwift.ensureSocketDir(normalized)
        try refuseSymlinksOnAncestors(normalized, allowRootAliasesOnTerminal: false)
    }

    /// Verifies `dirPath` is a user-owned, non-symlink `0700` directory via `OwoCtlSwift.verifySocketDir`.
    public static func verifySecureDirectory(_ dirPath: String) throws {
        try validateSafePath(dirPath)
        let normalized = collapseRepeatedSlashes(dirPath)
        try refuseSymlinksOnAncestors(normalized, allowRootAliasesOnTerminal: false)
        try OwoCtlSwift.verifySocketDir(normalized)
    }

    /// Collapses repeated slashes, trailing slashes, and `.` segments, preserving a leading `/`.
    public static func collapseRepeatedSlashes(_ path: String) -> String {
        OwoCtlSwift.collapseRepeatedSlashes(path)
    }

    /// Parent directory of a collapsed path, or `"."` when the path has no slash.
    public static func parentDirectory(of collapsedPath: String) -> String {
        let parent = (collapsedPath as NSString).deletingLastPathComponent
        return parent.isEmpty ? "." : parent
    }

    /// Refuses symlinks on `path` and every existing ancestor, permitting only `/tmp` and `/var`.
    /// When `allowRootAliasesOnTerminal` is `false`, `/tmp` and `/var` are allowed strictly as
    /// non-terminal ancestors (never as the terminal path component itself).
    public static func refuseSymlinksOnAncestors(
        _ path: String,
        allowRootAliasesOnTerminal: Bool = true
    ) throws {
        try OwoCtlSwift.refuseSymlinksOnAncestors(
            path,
            allowRootAliasesOnTerminal: allowRootAliasesOnTerminal
        )
    }
}
