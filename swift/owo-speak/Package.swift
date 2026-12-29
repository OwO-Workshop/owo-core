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
        .library(name: "SpeakCameraContract", targets: ["SpeakCameraContract"]),
        .library(name: "SpeakSkin", targets: ["SpeakSkin"]),
        .executable(name: "owo-speak", targets: ["OwoSpeakApp"]),
        .executable(name: "owo-core-xpc", targets: ["OwoSpeakXPCService"]),
    ],
    dependencies: [
        .package(path: "../owo-sdk"),
    ],
    targets: [
        .target(
            name: "OwoSpeakCore",
            dependencies: [
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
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
            name: "SpeakCameraContract",
            dependencies: [
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
            ],
            path: "Sources/SpeakCameraContract"
        ),
        .target(
            name: "SpeakSkin",
            dependencies: [
                "OwoSpeakCore",
                "OwoSpeakXPC",
                "SpeakCameraContract",
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
            ],
            path: "Sources/SpeakSkin"
        ),
        .executableTarget(
            name: "OwoSpeakApp",
            dependencies: [
                "OwoSpeakCore",
                "OwoSpeakXPC",
                "SpeakCameraContract",
                "SpeakSkin",
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
            ],
            path: "Sources/OwoSpeakApp"
        ),
        .testTarget(
            name: "OwoSpeakCoreTests",
            dependencies: [
                "OwoSpeakCore",
                "OwoSpeakXPC",
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
            ],
            path: "Tests/OwoSpeakCoreTests"
        ),
        .testTarget(
            name: "SpeakCameraContractTests",
            dependencies: [
                "SpeakCameraContract",
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
            ],
            path: "Tests/SpeakCameraContractTests"
        ),
        .testTarget(
            name: "SpeakSkinTests",
            dependencies: [
                "OwoSpeakCore",
                "OwoSpeakXPC",
                "SpeakCameraContract",
                "SpeakSkin",
                .product(name: "OwoCtlSwift", package: "owo-sdk"),
                .product(name: "OwoKit", package: "owo-sdk"),
            ],
            path: "Tests/SpeakSkinTests"
        ),
    ]
)
