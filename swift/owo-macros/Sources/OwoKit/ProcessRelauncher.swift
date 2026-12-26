import Darwin
import Foundation

/// Plans and executes a clean, injection-free, non-focus-stealing process relaunch for OwO companion
/// `.app` bundles and raw CLI binaries (e.g. after macOS 15 TCC denial caching requires a fresh process).
public enum ProcessRelauncher {
    public struct LaunchCommand: Sendable, Equatable {
        public let executablePath: String
        public let arguments: [String]

        public init(executablePath: String, arguments: [String]) {
            self.executablePath = executablePath
            self.arguments = arguments
        }
    }

    /// Returns `true` when running as a `launchd` `KeepAlive` job matching `serviceLabel`, where
    /// exiting cleanly lets `launchd` respawn with the original arguments without racing `/usr/bin/open`.
    public static func isLaunchdSupervised(
        serviceLabel: String,
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> Bool {
        guard !serviceLabel.isEmpty else { return false }
        if environment["LAUNCH_JOB_LABEL"] == serviceLabel {
            return true
        }
        return environment["XPC_SERVICE_NAME"] == serviceLabel
    }

    /// Builds a bounded `/bin/sh -c` command that waits up to 10 s for `currentPid` (`> 0`) to exit and
    /// reopens the `.app` bundle via `/usr/bin/open -g` (strictly non-focus-stealing, forwarding
    /// non-`-psn_*` args) or re-execs the raw CLI binary using strictly positional arguments.
    public static func planCommand(
        currentPid: Int32,
        bundlePath: String?,
        executablePath: String,
        processArguments: [String]
    ) -> LaunchCommand {
        let filteredArgs = processArguments.filter { !$0.hasPrefix("-psn_") }
        let waitLoop = "i=0; while kill -0 -- \"$pid\" 2>/dev/null && [ \"$i\" -lt 100 ]; do /bin/sleep 0.1; i=$((i+1)); done; kill -0 -- \"$pid\" 2>/dev/null && exit 0"
        if let bundlePath, bundlePath.hasSuffix(".app") {
            // Prefix relative paths with "./" so `-`-prefixed names or scheme-like strings cannot be
            // parsed as `/usr/bin/open` options or URLs even when `--args` prevents using `--`.
            let safeBundlePath = (bundlePath.hasPrefix("/") || bundlePath.hasPrefix("./"))
                ? bundlePath
                : "./" + bundlePath
            if filteredArgs.isEmpty {
                return LaunchCommand(
                    executablePath: "/bin/sh",
                    arguments: [
                        "-c",
                        "pid=\"$1\"; app=\"$2\"; \(waitLoop); /usr/bin/open -g -- \"$app\"",
                        "_",
                        String(currentPid),
                        safeBundlePath,
                    ]
                )
            }
            return LaunchCommand(
                executablePath: "/bin/sh",
                arguments: [
                    "-c",
                    "pid=\"$1\"; app=\"$2\"; shift 2; \(waitLoop); /usr/bin/open -g \"$app\" --args \"$@\"",
                    "_",
                    String(currentPid),
                    safeBundlePath,
                ] + filteredArgs
            )
        }
        return LaunchCommand(
            executablePath: "/bin/sh",
            arguments: [
                "-c",
                "pid=\"$1\"; shift; \(waitLoop); exec -- \"$@\"",
                "_",
                String(currentPid),
                executablePath,
            ] + filteredArgs
        )
    }

    /// Spawns the detached relaunch helper (skipped when `launchd` `KeepAlive` already supervises
    /// `serviceLabel`) and calls `initiateShutdown` to exit the current process cleanly.
    ///
    /// `serviceLabel` is required without a default so daemon callers explicitly declare their `launchd`
    /// job label (or pass `nil` for non-supervised CLI invocations).
    public static func relaunchCurrentProcess(
        serviceLabel: String?,
        currentPid: Int32 = Darwin.getpid(),
        bundlePath: String? = Bundle.main.bundlePath,
        executablePath: String = CommandLine.arguments.first ?? "",
        processArguments: [String] = Array(CommandLine.arguments.dropFirst()),
        environment: [String: String] = ProcessInfo.processInfo.environment,
        spawn: (LaunchCommand) throws -> Void = defaultSpawn,
        initiateShutdown: () -> Void
    ) -> Bool {
        guard currentPid > 0 else { return false }
        if let serviceLabel, isLaunchdSupervised(serviceLabel: serviceLabel, environment: environment) {
            initiateShutdown()
            return true
        }
        let normalizedBundle = bundlePath.flatMap { $0.hasSuffix(".app") ? $0 : nil }
        if normalizedBundle == nil && executablePath.isEmpty {
            return false
        }
        let command = planCommand(
            currentPid: currentPid,
            bundlePath: normalizedBundle,
            executablePath: executablePath,
            processArguments: processArguments
        )
        do {
            try spawn(command)
        } catch {
            return false
        }
        initiateShutdown()
        return true
    }

    public static func defaultSpawn(_ command: LaunchCommand) throws {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: command.executablePath)
        process.arguments = command.arguments
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        try process.run()
    }
}
