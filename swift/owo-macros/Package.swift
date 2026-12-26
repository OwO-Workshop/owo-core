// swift-tools-version: 6.0

import PackageDescription

let package = Package(
    name: "owo-macros",
    platforms: [
        .macOS(.v15)
    ],
    products: [
        .library(
            name: "OwoCtlSwift",
            targets: ["OwoCtlSwift"]
        ),
        .library(
            name: "OwoKit",
            targets: ["OwoKit"]
        ),
        .library(
            name: "OwoMacros",
            targets: ["OwoMacros"]
        ),
        .library(
            name: "OwoMacrosUI",
            targets: ["OwoMacrosUI"]
        ),
        .executable(
            name: "owo-macrosd",
            targets: ["owo-macrosd"]
        ),
    ],
    dependencies: [],
    targets: [
        .target(
            name: "OwoCtlSwift",
            dependencies: [],
            path: "Sources/OwoCtlSwift"
        ),
        .target(
            name: "OwoKit",
            dependencies: ["OwoCtlSwift"],
            path: "Sources/OwoKit"
        ),
        .target(
            name: "OwoMacros",
            dependencies: ["OwoCtlSwift", "OwoKit"],
            path: "Sources/OwoMacros/Core"
        ),
        .target(
            name: "OwoMacrosUI",
            dependencies: ["OwoMacros", "OwoCtlSwift", "OwoKit"],
            path: "Sources/OwoMacros/UI"
        ),
        .executableTarget(
            name: "owo-macrosd",
            dependencies: ["OwoCtlSwift", "OwoKit", "OwoMacros", "OwoMacrosUI"],
            path: "Sources/OwoMacros/Daemon"
        ),
        .testTarget(
            name: "OwoCtlSwiftTests",
            dependencies: ["OwoCtlSwift"],
            path: "Tests/OwoCtlSwiftTests",
            resources: [.copy("Fixtures")]
        ),
        .testTarget(
            name: "OwoKitTests",
            dependencies: ["OwoKit", "OwoCtlSwift"],
            path: "Tests/OwoKitTests"
        ),
        .testTarget(
            name: "OwoMacrosTests",
            dependencies: ["OwoMacros", "OwoMacrosUI", "OwoCtlSwift", "OwoKit"],
            path: "Tests/OwoMacrosTests"
        ),
    ]
)
