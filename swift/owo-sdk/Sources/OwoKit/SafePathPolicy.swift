import Darwin
import Foundation
import OwoCtlSwift

/// Canonical POSIX path policy shared by `InstanceLock` and `SafeFileStore`.
///
/// Darwin `/tmp` and `/var` root aliases are the only permitted ancestor symlinks.
/// `/etc`, user/project links, NUL/control bytes, and `..` traversal fail closed.
public enum SafePathPolicy {
    /// Darwin system root aliases that may be symlinks (`/tmp -> private/tmp`, `/var -> private/var`).
    public static let allowedDarwinRootAliases: Set<String> = ["/tmp", "/var"]

    /// Rejects empty paths, NUL/control bytes, and `..` components.
    public static func validateSafePath(_ path: String) throws {
        let bytes = Array(path.utf8)
        if bytes.isEmpty {
            throw OwoCtlError.invalidPath(path: "", reason: "path is empty")
        }
        if bytes.contains(where: { $0 == 0 || $0 < 0x20 }) {
            throw OwoCtlError.invalidPath(path: path, reason: "path contains NUL or control bytes")
        }
        for component in path.split(separator: "/") where component == ".." {
            throw OwoCtlError.invalidPath(path: path, reason: "path contains disallowed '..' traversal")
        }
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
