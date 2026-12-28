// swift-tools-version: 6.0

import PackageDescription

let package = Package(
    name: "owo-sdk",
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
    ]
)
