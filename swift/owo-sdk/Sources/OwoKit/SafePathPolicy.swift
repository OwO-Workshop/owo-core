import Darwin
import Foundation
import OwoCtlSwift

/// Canonical POSIX path policy shared by `InstanceLock`, `SafeFileStore`, and OwO daemons.
///
/// Darwin `/tmp` and `/var` root aliases are the only permitted ancestor symlinks.
/// `/etc`, user/project links, NUL/control bytes, URL schemes, and `..` traversal fail closed.
public enum SafePathPolicy {
    /// Darwin system root aliases that may be symlinks (`/tmp -> private/tmp`, `/var -> private/var`).
    public static let allowedDarwinRootAliases: Set<String> = ["/tmp", "/var"]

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
        let bytes = Array(path.utf8)
        if bytes.isEmpty {
            throw OwoCtlError.invalidPath(path: "", reason: "path is empty")
        }
        if bytes.contains(where: { $0 == 0 || $0 < 0x20 || $0 == 0x7F }) {
            throw OwoCtlError.invalidPath(path: path, reason: "path contains NUL or control bytes")
        }
        let lower = path.lowercased()
        if lower.hasPrefix("http://") || lower.hasPrefix("https://") || lower.hasPrefix("file://") {
            throw OwoCtlError.invalidPath(path: path, reason: "URL schemes are forbidden")
        }
        for component in path.split(separator: "/") where component == ".." {
            throw OwoCtlError.invalidPath(path: path, reason: "path contains disallowed '..' traversal")
        }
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

    /// Collapses repeated slashes and a trailing slash, preserving a leading `/`.
    public static func collapseRepeatedSlashes(_ path: String) -> String {
        guard path.contains("//") || (path.count > 1 && path.hasSuffix("/")) else {
            return path
        }
        let isAbsolute = path.hasPrefix("/")
        let parts = path.split(separator: "/", omittingEmptySubsequences: true)
        if parts.isEmpty {
            return isAbsolute ? "/" : ""
        }
        let joined = parts.joined(separator: "/")
        return isAbsolute ? "/" + joined : joined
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
        try validateSafePath(path)
        var current = collapseRepeatedSlashes(path)
        var isTerminal = true
        var visited = Set<String>()
        while !current.isEmpty && current != "/" && !visited.contains(current) {
            visited.insert(current)
            var st = Darwin.stat()
            if Darwin.lstat(current, &st) == 0, (st.st_mode & S_IFMT) == S_IFLNK {
                let allowedAlias = (allowRootAliasesOnTerminal || !isTerminal)
                    && allowedDarwinRootAliases.contains(current)
                if !allowedAlias {
                    throw OwoCtlError.symlinkRefused(current)
                }
            }
            let parent = (current as NSString).deletingLastPathComponent
            if parent == current { break }
            current = parent
            isTerminal = false
        }
    }
}
