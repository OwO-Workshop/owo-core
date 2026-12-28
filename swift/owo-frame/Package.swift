// swift-tools-version: 6.0

import PackageDescription

let package = Package(
    name: "owo-frame",
    platforms: [
        .macOS(.v15),
    ],
    products: [
        .library(
            name: "OwoFrameCore",
            targets: ["OwoFrameCore"]
        ),
        .executable(
            name: "owo-frame",
            targets: ["owo-frame"]
        ),
    ],
    dependencies: [
        .package(path: "../owo-sdk"),
    ],
    targets: [
        .target(
            name: "OwoFrameCore",
            dependencies: [
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
            ],
            path: "Sources/OwoFrameCore"
        ),
        .executableTarget(
            name: "owo-frame",
            dependencies: [
                "OwoFrameCore",
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
            ],
            path: "Sources/OwoFrameApp"
        ),
        .testTarget(
            name: "OwoFrameTests",
            dependencies: [
                "OwoFrameCore",
                "owo-frame",
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
            ],
            path: "Tests/OwoFrameTests"
        ),
    ]
)
