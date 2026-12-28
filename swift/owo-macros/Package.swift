// swift-tools-version: 6.0

import PackageDescription

let package = Package(
    name: "owo-macros",
    platforms: [
        .macOS(.v15)
    ],
    products: [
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
    dependencies: [
        .package(path: "../owo-sdk"),
    ],
    targets: [
        .target(
            name: "OwoMacros",
            dependencies: [
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
            ],
            path: "Sources/OwoMacros/Core"
        ),
        .target(
            name: "OwoMacrosUI",
            dependencies: [
                "OwoMacros",
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
            ],
            path: "Sources/OwoMacros/UI"
        ),
        .executableTarget(
            name: "owo-macrosd",
            dependencies: [
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
                "OwoMacros",
                "OwoMacrosUI",
            ],
            path: "Sources/OwoMacros/Daemon"
        ),
        .testTarget(
            name: "OwoMacrosTests",
            dependencies: [
                "OwoMacros",
                "OwoMacrosUI",
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
            ],
            path: "Tests/OwoMacrosTests"
        ),
    ]
)
