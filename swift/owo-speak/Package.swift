// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "owo-speak",
    platforms: [
        .macOS(.v15),
    ],
    products: [
        .library(name: "OwoSpeakCore", targets: ["OwoSpeakCore"]),
        .library(name: "OwoSpeakXPC", targets: ["OwoSpeakXPC"]),
        .library(name: "SpeakSkin", targets: ["SpeakSkin"]),
        .executable(name: "owo-speak", targets: ["OwoSpeakApp"]),
        .executable(name: "owo-core-xpc", targets: ["OwoSpeakXPCService"]),
    ],
    dependencies: [
        .package(path: "../owo-macros"),
    ],
    targets: [
        .target(
            name: "OwoSpeakCore",
            dependencies: [
                .product(name: "OwoCtlSwift", package: "owo-macros"),
                .product(name: "OwoKit", package: "owo-macros"),
            ],
            path: "Sources/OwoSpeakCore"
        ),
        .target(
            name: "OwoSpeakXPC",
            dependencies: ["OwoSpeakCore"],
            path: "Sources/OwoSpeakXPC/Lib"
        ),
        .executableTarget(
            name: "OwoSpeakXPCService",
            dependencies: ["OwoSpeakCore", "OwoSpeakXPC"],
            path: "Sources/OwoSpeakXPC/Service"
        ),
        .target(
            name: "SpeakSkin",
            dependencies: [
                "OwoSpeakCore",
                "OwoSpeakXPC",
                .product(name: "OwoCtlSwift", package: "owo-macros"),
                .product(name: "OwoKit", package: "owo-macros"),
            ],
            path: "Sources/SpeakSkin"
        ),
        .executableTarget(
            name: "OwoSpeakApp",
            dependencies: [
                "OwoSpeakCore",
                "OwoSpeakXPC",
                "SpeakSkin",
                .product(name: "OwoCtlSwift", package: "owo-macros"),
                .product(name: "OwoKit", package: "owo-macros"),
            ],
            path: "Sources/OwoSpeakApp"
        ),
        .testTarget(
            name: "OwoSpeakCoreTests",
            dependencies: [
                "OwoSpeakCore",
                "OwoSpeakXPC",
                .product(name: "OwoCtlSwift", package: "owo-macros"),
                .product(name: "OwoKit", package: "owo-macros"),
            ],
            path: "Tests/OwoSpeakCoreTests"
        ),
        .testTarget(
            name: "SpeakSkinTests",
            dependencies: [
                "OwoSpeakCore",
                "OwoSpeakXPC",
                "SpeakSkin",
                .product(name: "OwoCtlSwift", package: "owo-macros"),
                .product(name: "OwoKit", package: "owo-macros"),
            ],
            path: "Tests/SpeakSkinTests"
        ),
    ]
)
